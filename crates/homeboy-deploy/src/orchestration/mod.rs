use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use homeboy_core::component::{resolve_component_scope, Component, ScopeCommand};
use homeboy_core::context::RemoteProjectContext;
use homeboy_core::error::{Error, Result};
use homeboy_core::project::Project;
use homeboy_engine_primitives::phase_timing::{PhaseTimer, PhaseTimingReport};
use homeboy_version::version;

use super::execution::{
    apply_release_batch, artifact_selection_evidence, batch_policy,
    execute_preflighted_component_deploy, release_artifact_plan, resolve_planned_release_artifact,
    PreparedComponentDeploy, ReleaseArtifactPlan,
};
use super::lifecycle::DeployObservation;
use super::orchestration_ref_checkout::{
    ExactRefCheckout, ExactRefIdentity, ExactRefRequest, InPlace,
};
use super::orchestration_tag_checkout::{
    checkout_resolved_deploy_tags, partition_shared_root_conflicts, resolve_deploy_tags,
    restore_branches,
};
use super::ownership;
use super::path_roots::{project_with_detected_path_roots, resolve_effective_remote_path};
use super::phase_clock;
use super::planning::{
    load_project_components_with_projection, local_deploy_version, plan_components,
    ExtensionSkippedComponent,
};
use super::types::{
    ComponentDeployResult, DeployConfig, DeployOrchestrationResult, DeploySummary,
    DeploymentProvenanceEvidence, VersionSource, VersionSources,
};
use super::version_overrides::fetch_remote_versions_for_project;
use homeboy_core::git::release_download::{ReleaseArtifactLease, ReleaseArtifactStore};

mod modes;
mod preflight;
mod prepared_payloads;
mod project_hooks;
mod smoke_check;

use modes::{extension_skipped_results, run_check_mode, run_dry_run_mode, CheckModeInput};
use preflight::{
    check_uncommitted_changes, check_unreleased_commits, guard_checkout_required_selectors,
    guard_head_matches_invocation_checkout, guard_local_build_source_freshness,
    local_build_components, sync_components, verify_expected_version, warn_non_default_branch,
};
#[cfg(test)]
use prepared_payloads::prepare_component_deployments;
use prepared_payloads::{prepare_component_deployments_with_payloads, PrepareDeploymentsInput};
use project_hooks::run_project_scoped_post_deploy_hook;
use smoke_check::run_post_deploy_smoke;

pub(super) enum PreparedDeployment {
    Complete(DeployOrchestrationResult),
    Apply(Box<PreparedDeploymentPlan>),
}

pub(super) struct PreparedDeploymentPlan {
    project: Project,
    components: Vec<Component>,
    config: DeployConfig,
    prepared_deployments: prepared_payloads::PreparedDeployments,
    deployment_provenance: BTreeMap<String, DeploymentProvenanceEvidence>,
    exact_ref_identities: HashMap<String, ExactRefIdentity>,
    deployed_refs: HashMap<String, String>,
    built_from_commits: HashMap<String, String>,
    _exact_ref_checkouts: Vec<ExactRefCheckout>,
    _tag_ref_checkouts: Vec<ExactRefCheckout>,
    /// Components `load_project_components_with_projection` could not resolve
    /// on this host (missing extension, unresolvable artifact, absent local
    /// checkout). `--outdated` reuses `--check`'s report-and-skip contract for
    /// these (line ~89 above), so they never reach `plan_components` and never
    /// appear in `prepared_deployments` — carrying them here is what lets
    /// `apply_prepared_components` name them in the real deploy result instead
    /// of dropping them once loading is done (Extra-Chill/extrachill-network#244).
    extension_skipped: Vec<ExtensionSkippedComponent>,
    /// Ordered preparation phases per component, completed by apply.
    phase_timings: HashMap<String, PhaseTimingReport>,
    release_failures: Vec<ComponentDeployResult>,
}

/// Record one shared `source.materialize` span on every component it served.
fn record_materialize(
    timers: &mut HashMap<String, PhaseTimer>,
    checkouts: &[ExactRefCheckout],
    started: Instant,
) {
    for checkout in checkouts {
        let id = &checkout.component.id;
        phase_clock::record(
            timers.entry(id.clone()).or_default(),
            &phase_clock::component_subject(id),
            "source.materialize",
            started,
        );
    }
}

pub(super) fn prepare_components(
    data_root: &std::path::Path,
    config: &DeployConfig,
    project: &Project,
    ctx: &RemoteProjectContext,
    base_path: &str,
    artifacts: &mut super::preparation::DeploymentArtifactStore,
    mut observation: Option<&mut DeployObservation>,
) -> Result<PreparedDeployment> {
    if let Some(observation) = observation.as_deref_mut() {
        observation.phase("source_resolution", false)?;
    }
    let mut effective_config = config.clone();
    let provisioned_extension_ref = std::env::var("HOMEBOY_DEPLOY_PROVISIONED_EXTENSION_REF")
        .ok()
        .filter(|value| !value.is_empty());
    let cli_release_ref = format!("v{}", homeboy_product_identity::product_version());
    // `--outdated` shares `--check`'s report-and-skip contract for a
    // component `load_project_components_with_projection` cannot resolve:
    // both are project-wide, read-only-ish passes where one unresolvable
    // component (no checkout and no GitHub Release to fall back to, a
    // non-GitHub `remote_url`, a monorepo `homeboy.json` not at the repo
    // root) must be reported and skipped, not abort the status/comparison of
    // every other component (#14813). A named/targeted deploy still fails
    // closed on the same failure.
    if !config.check && config.has_requested_refs() {
        let snapshot = homeboy_core::project::StandaloneComponentConfigSnapshot::load();
        for attachment in &project.components {
            if project.remote_path_owner(&attachment.id) != attachment.id
                || (!config.component_ids.is_empty()
                    && !config.component_ids.contains(&attachment.id))
            {
                continue;
            }
            let component = super::planning::resolve_project_component(
                project,
                &attachment.id,
                Some(&snapshot),
                config.prepared_projection.as_ref(),
            )?;
            if component.is_active_lifecycle()
                && component
                    .extensions
                    .as_ref()
                    .is_some_and(|extensions| !extensions.is_empty())
            {
                homeboy_core::extension::lifecycle::install_for_component_release(
                    &component,
                    "https://github.com/Extra-Chill/homeboy",
                    &cli_release_ref,
                    provisioned_extension_ref.as_deref(),
                )?;
            }
        }
    }
    let mut loaded = load_project_components_with_projection(
        project,
        &config.component_ids,
        config.check || config.outdated,
        config.prepared_projection.as_ref(),
    )?;
    let project = project_with_detected_path_roots(
        project,
        &loaded.path_claimants,
        base_path,
        &ctx.client,
        "deploy",
    );
    let conflicts =
        ownership::validate_selection(&project, base_path, &mut effective_config, &mut loaded)?;
    let config = &effective_config;
    validate_preflighted_component_identities(&loaded.deployable, config)?;
    validate_supported_build_configs(&loaded.deployable)?;
    super::release_source::bind_release_sources(&project, config, &mut loaded.deployable)?;

    // In check mode, components whose required extensions are missing are skipped
    // (not hard-failed) so the read-only diff still reports everything else.
    // If nothing is deployable but components were extension-skipped, surface those
    // as skipped check results instead of erroring with "no deployable components".
    if config.check
        && loaded.deployable.is_empty()
        && (!loaded.extension_skipped.is_empty() || !conflicts.is_empty())
    {
        let results = extension_skipped_results(&loaded.extension_skipped, &project, base_path);
        let skipped = results.len() as u32;
        let mut result = DeployOrchestrationResult {
            results,
            summary: DeploySummary {
                total: skipped,
                succeeded: 0,
                failed: 0,
                skipped,
            },
            deploy_run_id: None,
        };
        ownership::append_conflicts(&mut result, conflicts);
        return Ok(PreparedDeployment::Complete(result));
    }

    // `--outdated` compares each resolvable component's local vs. remote
    // version; a component that could not even be resolved was never part of
    // that comparison. If *every* component ended up unresolvable, the
    // downstream "no outdated components found" a moment later would be
    // read as "compared everything, nothing needs an update" — the exact
    // silent false negative #14813 exists to kill for an unattended
    // `--outdated` poll. Fail loudly here instead, naming every component
    // that could not be resolved and why.
    if config.outdated && loaded.deployable.is_empty() && !loaded.extension_skipped.is_empty() {
        let names: Vec<String> = loaded
            .extension_skipped
            .iter()
            .map(|skip| format!("{}: {}", skip.id, skip.reason))
            .collect();
        return Err(Error::validation_invalid_argument(
            "outdated",
            format!(
                "--outdated could not resolve any of the {} configured component(s); nothing was compared",
                names.len()
            ),
            None,
            Some(names),
        ));
    }

    if loaded.deployable.is_empty() {
        let unresolved: Vec<String> = loaded
            .extension_skipped
            .iter()
            .map(|skip| format!("{} ({})", skip.id, skip.reason))
            .collect();
        let skipped_report: Vec<String> =
            loaded.skipped.iter().cloned().chain(unresolved).collect();
        let message = if skipped_report.is_empty() {
            "No components configured for project".to_string()
        } else {
            format!(
                "No deployable components found — {} component(s) skipped: {}",
                skipped_report.len(),
                skipped_report.join(", ")
            )
        };
        return Err(Error::validation_invalid_argument(
            "componentIds",
            message,
            None,
            Some(vec![
                "A component is deployable when it has a buildArtifact, an extension that resolves an artifact_pattern, or deploy_strategy: \"git\", \"file\", or \"command\".".to_string(),
                "If the component builds via an extension, declare that extension in its homeboy.json (e.g. \"extensions\": { \"<ext>\": {} }) so the artifact can be resolved.".to_string(),
                "Sync the component's homeboy.json config into the project: homeboy project components attach-path <project> <local_path>.".to_string(),
                "Inspect the effective config with: homeboy component show <id>".to_string(),
            ]),
        ));
    }

    let preview_release_packages =
        super::release_source::previews_release_packages(&project, config);

    // Exact-ref selection must inspect the requested tree, not the caller's
    // checkout. Defer outdated filtering until its payloads have been built.
    let mut selection_config = config.clone();
    if config.outdated && config.has_requested_refs() {
        selection_config.outdated = false;
        selection_config.all = true;
    }
    let command_targets = crate::command_target::resolve_targets(&loaded.deployable, config)?;
    let planned = plan_components(
        &selection_config,
        &loaded.deployable,
        &loaded.skipped,
        &project,
        base_path,
        &ctx.client,
        &command_targets,
    )?;
    if preview_release_packages {
        let shipping = planned
            .components
            .iter()
            .filter(|component| !planned.preview_only.contains_key(&component.id))
            .cloned()
            .collect::<Vec<_>>();
        if !shipping.is_empty() {
            preflight::guard_deployment_provenance(&project, &shipping, &mut effective_config)?;
        }
        let mut result = modes::run_release_package_preview(
            &planned,
            &project,
            base_path,
            &effective_config,
            &mut artifacts.release_artifacts,
            &command_targets,
            &ctx.client,
        )?;
        let unresolved = extension_skipped_results(&loaded.extension_skipped, &project, base_path);
        result.summary.skipped += unresolved.len() as u32;
        result.summary.total += unresolved.len() as u32;
        result.results.extend(unresolved);
        attach_version_sources(&mut result, &planned.components);
        return Ok(PreparedDeployment::Complete(result));
    }
    let planned_remote_versions = planned.remote_versions;
    let components = planned.components;

    if components.is_empty() {
        return Ok(PreparedDeployment::Complete(DeployOrchestrationResult {
            results: vec![],
            summary: DeploySummary {
                total: 0,
                succeeded: 0,
                failed: 0,
                skipped: 0,
            },
            deploy_run_id: None,
        }));
    }

    // A selector that names a specific source ref has nothing to select from
    // on a component with no local checkout (#14782). Fail with a clear,
    // targeted message before any other guard gets a chance to degrade into a
    // vaguer "not a git repository" error on a path that was never expected
    // to exist.
    guard_checkout_required_selectors(&components, config)?;

    // This must precede artifact resolution and every source operation below.
    // Strict project policy failures are therefore unable to trigger a build,
    // checkout/pull, dependency install, or remote deployment mutation.
    let deployment_provenance =
        preflight::guard_deployment_provenance(&project, &components, &mut effective_config)?;
    let config = &effective_config;

    // Remote-path resolution is a pre-mutation guard: it fails closed so a real
    // deploy never writes to an unresolved destination. Read-only modes
    // (`--check`, `--dry-run`) return before touching any remote, and a project
    // can legitimately include a component whose remote path is not resolvable
    // on this host (e.g. a CLI binary with no `remote_path`). Validating it there
    // aborts the whole status probe with "Path cannot be empty" before checking
    // anything. Skip the guard for non-mutating modes. (#8190)
    if !config.check && !config.dry_run {
        validate_effective_remote_paths(&components, &project, base_path)?;
    }

    // A valid receipt for the installed version is the canonical check
    // authority. Do not even resolve a release download for those targets.
    let mut release_components = components.clone();
    if config.check {
        let installed =
            fetch_remote_versions_for_project(&components, Some(&project), base_path, &ctx.client)
                .versions;
        release_components.retain(|component| {
            let target =
                super::path_roots::resolve_effective_remote_path(&project, component, base_path)
                    .unwrap_or_default();
            let exclusions = resolve_component_scope(component, ScopeCommand::Deploy).exclude;
            !installed.get(&component.id).is_some_and(|version| {
                matches!(
                    super::receipt::load(
                        data_root,
                        &project,
                        &component.id,
                        &target,
                        version,
                        &exclusions
                    ),
                    Ok(Some(_))
                )
            })
        });
    }
    let (resolved_release_artifacts, unavailable_canonical_packages) =
        resolve_release_artifacts_for_deploy(
            &release_components,
            &project,
            config,
            &mut artifacts.release_artifacts,
        )?;

    // Remove failed release selections before any local build or apply step.
    // Check mode keeps them to report canonical-package availability instead.
    let mut components = components;
    let mut release_failures = Vec::new();
    if !config.check && !unavailable_canonical_packages.is_empty() {
        components.retain(|component| {
            let Some(error) = unavailable_canonical_packages.get(&component.id) else {
                return true;
            };
            let remote = planned_remote_versions
                .as_ref()
                .and_then(|versions| versions.get(&component.id));
            release_failures.push(
                ComponentDeployResult::new_for_project(component, &project, base_path)
                    .with_versions(local_deploy_version(component), remote.cloned())
                    .with_release_asset_failure(error),
            );
            false
        });
    }

    // Materialize exact source for real deploys and outdated previews, which
    // both need the package for content comparison.
    // A clean checkout already at the resolved commit builds in place; every
    // other (repository, commit) pair is materialized once as a full tree.
    // Shared materialization time is attributed to every component it served.
    let mut timers: HashMap<String, PhaseTimer> = HashMap::new();
    let exact_ref_checkouts =
        if (!config.dry_run || config.outdated) && !config.check && config.has_requested_refs() {
            let requests: Vec<ExactRefRequest<'_>> = components
                .iter()
                .filter_map(|component| {
                    config
                        .requested_ref_for(&component.id)
                        .map(|requested_ref| ExactRefRequest {
                            component,
                            requested_ref,
                            accepted_sha: config.resolved_ref_for(&component.id),
                        })
                })
                .collect();
            let started = Instant::now();
            let checkouts =
                ExactRefCheckout::materialize_all(&requests, Some(&project), InPlace::Allow)?;
            record_materialize(&mut timers, &checkouts, started);
            checkouts
        } else {
            Vec::new()
        };
    let exact_ref_identities: HashMap<String, ExactRefIdentity> = exact_ref_checkouts
        .iter()
        .map(|checkout| (checkout.component.id.clone(), checkout.identity.clone()))
        .collect();
    if !exact_ref_checkouts.is_empty() {
        let materialized: Vec<_> = exact_ref_checkouts
            .iter()
            .map(|checkout| checkout.component.clone())
            .collect();
        ownership::validate_materialized_paths(
            &project,
            base_path,
            config,
            &loaded.path_claimants,
            &materialized,
        )?;
    }
    for checkout in &exact_ref_checkouts {
        if checkout
            .component
            .extensions
            .as_ref()
            .is_some_and(|extensions| !extensions.is_empty())
        {
            homeboy_core::extension::lifecycle::install_for_component_release(
                &checkout.component,
                "https://github.com/Extra-Chill/homeboy",
                &cli_release_ref,
                provisioned_extension_ref.as_deref(),
            )?;
        }
        prepare_materialized_source(
            timers.entry(checkout.component.id.clone()).or_default(),
            checkout,
            config.skip_deps_hydration,
            true,
        )?;
    }
    if let Some(artifact) = config.prepared_artifact.as_ref() {
        for checkout in &exact_ref_checkouts {
            artifact.validate_exact_source(
                &checkout.component.id,
                config.expected_version.as_deref(),
                &checkout.identity.resolved_sha,
            )?;
        }
    }
    let components = if exact_ref_checkouts.is_empty() {
        components
    } else {
        exact_ref_checkouts
            .iter()
            .map(|checkout| checkout.component.clone())
            .collect()
    };

    // Gather versions. A component resolved without a local checkout falls
    // back to the version implied by its GitHub repository's latest release
    // tag (#14782) — the only "local" version authority it has.
    let mut local_versions = deploy_local_versions(&components, config, &command_targets);
    let local_build_components = local_build_components(&components, &resolved_release_artifacts);
    version::validate_component_versions(&local_build_components)?;
    // `--outdated` planning already probed these components; reuse that pass
    // unless exact-ref materialization replaced the components it probed.
    let reusable_remote_versions = planned_remote_versions
        .filter(|_| exact_ref_checkouts.is_empty())
        .map(|versions| {
            versions
                .into_iter()
                .filter(|(id, _)| components.iter().any(|component| &component.id == id))
                .collect::<HashMap<_, _>>()
        });
    let remote_versions = if let Some(versions) = reusable_remote_versions {
        versions
    } else if config.outdated
        || config.behind_upstream
        || config.dry_run
        || config.check
        || !command_targets.is_empty()
        || !local_build_components.is_empty()
    {
        let started = Instant::now();
        let versions =
            fetch_remote_versions_for_project(&components, Some(&project), base_path, &ctx.client)
                .versions;
        homeboy_core::log_status!(
            "deploy",
            "phase=selection.remote_versions components={} duration_ms={}",
            components.len(),
            started.elapsed().as_millis()
        );
        versions
    } else {
        HashMap::new()
    };

    // Dry-run is an approval artifact, so it must reject a non-default --head
    // source unless the same explicit --force approval required by --confirm-dangerous exists.
    if config.head && !config.skip_build {
        warn_non_default_branch(&local_build_components, config)?;
    }

    // Check and plan-only dry runs return early without building or deploying.
    if config.check {
        let mut result = run_check_mode(CheckModeInput {
            data_root,
            components: &components,
            local_versions: &local_versions,
            remote_versions: &remote_versions,
            extension_skipped: &loaded.extension_skipped,
            project: &project,
            base_path,
            config,
            client: &ctx.client,
            canonical_packages: &resolved_release_artifacts,
            unavailable_canonical_packages: &unavailable_canonical_packages,
        });
        attach_version_sources(&mut result, &components);
        ownership::append_conflicts(&mut result, conflicts);
        return Ok(PreparedDeployment::Complete(result));
    }
    if config.dry_run && !(config.outdated && config.has_requested_refs()) {
        let mut result = run_dry_run_mode(
            &components,
            &local_versions,
            &remote_versions,
            &project,
            base_path,
            config,
            &command_targets,
        )?;
        for (row, component) in result.results.iter_mut().zip(&components) {
            modes::complete_install_preview(
                row,
                component,
                &project,
                base_path,
                &ctx.client,
                config,
            );
        }
        result.summary.failed = result
            .results
            .iter()
            .filter(|row| row.status == "failed")
            .count() as u32;
        append_release_failures(&mut result, release_failures);
        attach_version_sources(&mut result, &components);
        return Ok(PreparedDeployment::Complete(result));
    }

    // Only local builds require mutable checkout safety checks. Release assets are
    // resolved and verified above and must not read or alter a source checkout.
    // Sync: pull latest changes before deploying (unless --no-pull or --skip-build)
    if !config.has_requested_refs() && !config.no_pull && !config.skip_build {
        sync_components(&local_build_components)?;
    }

    guard_local_build_source_freshness(&local_build_components, config)?;

    // Confirm the invocation checkout still matches the registered source.
    if config.head && !config.skip_build {
        // Fail closed when the invocation checkout has advanced past the
        // registered checkout --head would actually build from (#7599).
        guard_head_matches_invocation_checkout(&local_build_components, config)?;
    }

    if !config.has_requested_refs() && !config.force {
        check_uncommitted_changes(&local_build_components)?;
    }

    // Check for HEAD-vs-tag gap before the tag checkout.
    if !config.has_requested_refs() && !config.head && !config.skip_build {
        check_unreleased_commits(&local_build_components, config)?;
    }

    // Resolve the deploy tag for each component (unless --head or --skip-build).
    //
    // Resolution happens against the pristine worktree, before any checkout, so
    // one component's detached checkout cannot rewind HEAD and downgrade a later
    // component's `--merged HEAD` tag lookup. Components that share a git root
    // but resolve to different commits cannot both be checked out in place — the
    // last checkout would otherwise silently supply the content for all of them
    // — so those are materialized into isolated detached worktrees (#9963).
    let mut tag_checkouts = Vec::new();
    let mut tag_ref_checkouts: Vec<ExactRefCheckout> = Vec::new();
    let mut materialized_tag_refs: HashMap<String, String> = HashMap::new();
    let mut components = components;
    let mut local_build_components = local_build_components;
    if !config.has_requested_refs() && !config.head && !config.skip_build {
        let resolved =
            resolve_deploy_tags(&local_build_components, config.expected_version.as_deref())?;
        let (mut in_place, mut materialized_tags) = partition_shared_root_conflicts(resolved);
        if config.expected_version.is_some() {
            // A pinned package build must not see ignored build output from the
            // configured checkout, even when its HEAD is already at the tag.
            let (source_only, packages): (Vec<_>, Vec<_>) = in_place
                .into_iter()
                .partition(|entry| entry.component.deploy_config().is_git_deploy());
            in_place = source_only;
            materialized_tags.extend(packages);
        }

        for entry in &materialized_tags {
            homeboy_core::log_status!(
                "deploy",
                "'{}' materializing tag {} in an isolated worktree",
                entry.component.id,
                entry.tag
            );
        }

        // Preserve the tag provenance label (including any stale-tag annotation)
        // so an isolated materialization reports exactly what an in-place tag
        // checkout would have reported.
        for entry in &materialized_tags {
            materialized_tag_refs.insert(entry.component.id.clone(), entry.provenance_ref());
        }

        // In-place tag checkouts below move HEAD, so these always materialize.
        let qualified_tags: Vec<_> = materialized_tags
            .iter()
            .map(|entry| format!("refs/tags/{}", entry.tag))
            .collect();
        let requests: Vec<ExactRefRequest<'_>> = materialized_tags
            .iter()
            .zip(&qualified_tags)
            .map(|(entry, tag)| ExactRefRequest {
                component: &entry.component,
                requested_ref: tag,
                accepted_sha: entry.tag_commit_sha.as_deref(),
            })
            .collect();
        let started = Instant::now();
        let materialized =
            ExactRefCheckout::materialize_all(&requests, Some(&project), InPlace::Never)?;
        record_materialize(&mut timers, &materialized, started);
        if !materialized.is_empty() {
            let rebound: Vec<_> = materialized
                .iter()
                .map(|checkout| checkout.component.clone())
                .collect();
            ownership::validate_materialized_paths(
                &project,
                base_path,
                config,
                &loaded.path_claimants,
                &rebound,
            )?;
        }
        for checkout in &materialized {
            prepare_materialized_source(
                timers.entry(checkout.component.id.clone()).or_default(),
                checkout,
                config.skip_deps_hydration,
                false,
            )?;
        }

        tag_checkouts = checkout_resolved_deploy_tags(in_place)?;

        // Repoint every materialized component at its isolated worktree so
        // version reads, packaging, and provenance all observe the tagged tree.
        for checkout in &materialized {
            let materialized_component = &checkout.component;
            for target in components
                .iter_mut()
                .chain(local_build_components.iter_mut())
                .filter(|candidate| candidate.id == materialized_component.id)
            {
                *target = materialized_component.clone();
            }
        }
        tag_ref_checkouts = materialized;
    }
    let components = components;

    version::validate_component_versions(&local_build_components)?;

    // Verify expected version if --version was specified
    if let Some(ref expected) = config.expected_version {
        if let Err(err) = verify_expected_version(&local_build_components, expected) {
            if !tag_checkouts.is_empty() {
                restore_branches(&tag_checkouts);
            }
            return Err(err);
        }
    }

    local_versions = deploy_local_versions(&components, config, &command_targets);

    // Build and validate every local artifact before the first remote write.
    if let Some(observation) = observation {
        observation.phase("build", false)?;
        // Payload preparation owns package construction and validation. Persist
        // its checkpoint before that work begins so interruption never reports
        // completed package work that was still in progress.
        observation.phase("package", false)?;
    }
    let mut prepared_deployments = match prepare_component_deployments_with_payloads(
        PrepareDeploymentsInput {
            components: &components,
            config,
            project: &project,
            base_path,
            local_versions: &local_versions,
            remote_versions: &remote_versions,
            release_artifacts: &resolved_release_artifacts,
            materialized_tags: &materialized_tag_refs,
        },
        artifacts,
    ) {
        Ok(prepared) => prepared,
        Err(failures) => {
            let failed = failures.len() as u32;
            if !tag_checkouts.is_empty() {
                restore_branches(&tag_checkouts);
            }
            let mut result = DeployOrchestrationResult {
                results: failures,
                summary: DeploySummary {
                    total: failed,
                    succeeded: 0,
                    failed,
                    skipped: 0,
                },
                deploy_run_id: None,
            };
            append_release_failures(&mut result, release_failures);
            attach_version_sources(&mut result, &components);
            return Ok(PreparedDeployment::Complete(result));
        }
    };

    if config.outdated && config.has_requested_refs() {
        let mut selected = Vec::new();
        let mut preview_results = Vec::new();
        // Each component's remote comparison is independent and read-only, so
        // the SSH round trips run with bounded concurrency. Decisions are
        // applied below in component order, so logs, errors, and the selected
        // set match a serial pass.
        let candidates: Vec<_> = prepared_deployments.deployments.drain(..).collect();
        let selection_started = Instant::now();
        let decisions = crate::parallel::map_bounded(
            candidates.iter().collect(),
            crate::parallel::remote_probe_concurrency(),
            |prepared| {
                let mut timer = PhaseTimer::new();
                let decision = phase_clock::time(
                    &mut timer,
                    &phase_clock::component_subject(&prepared.component.id),
                    "selection.remote_compare",
                    || outdated_selection_decision(data_root, &project, prepared, &ctx.client),
                );
                (decision, timer)
            },
        );
        homeboy_core::log_status!(
            "deploy",
            "phase=selection.remote_compare components={} duration_ms={}",
            candidates.len(),
            selection_started.elapsed().as_millis()
        );
        for (prepared, (decision, selection_timer)) in candidates.into_iter().zip(decisions) {
            let (changed, reason) = decision?;
            homeboy_core::log_status!(
                "deploy",
                "{}: {}",
                prepared.component.id,
                if changed {
                    reason
                } else {
                    "remote version and recorded content match"
                }
            );
            if config.dry_run {
                let id = &prepared.component.id;
                let mut report = timers.get(id).cloned().unwrap_or_default().into_report();
                report
                    .spans
                    .extend(prepared.phase_timings.spans.iter().cloned());
                report.spans.extend(selection_timer.into_report().spans);
                let mut entry = modes::outdated_preview_result(
                    &prepared,
                    &project,
                    base_path,
                    exact_ref_identities.get(id),
                    changed.then_some(reason),
                )?
                .with_phase_timings(report);
                modes::complete_install_preview(
                    &mut entry,
                    &prepared.component,
                    &project,
                    base_path,
                    &ctx.client,
                    config,
                );
                preview_results.push(entry);
            } else if changed {
                selected.push(prepared);
            }
        }
        prepared_deployments.deployments = selected;
        if config.dry_run || prepared_deployments.is_empty() {
            let mut result = DeployOrchestrationResult {
                summary: DeploySummary {
                    total: preview_results.len() as u32,
                    succeeded: 0,
                    failed: preview_results
                        .iter()
                        .filter(|row| row.status == "failed")
                        .count() as u32,
                    skipped: 0,
                },
                results: preview_results,
                deploy_run_id: None,
            };
            append_release_failures(&mut result, release_failures);
            attach_version_sources(&mut result, &components);
            return Ok(PreparedDeployment::Complete(result));
        }
    }

    let mut phase_timings: HashMap<String, PhaseTimingReport> = prepared_deployments
        .iter()
        .map(|prepared| {
            let id = prepared.component.id.clone();
            let mut report = timers.remove(&id).unwrap_or_default().into_report();
            report
                .spans
                .extend(prepared.phase_timings.spans.iter().cloned());
            (id, report)
        })
        .collect();

    // Re-probe immediately before the first destructive write. A same-version
    // mismatch is remote-only content drift, not an ordinary local update.
    for prepared in prepared_deployments.iter() {
        let exclusions = resolve_component_scope(&prepared.component, ScopeCommand::Deploy).exclude;
        let mut timer = PhaseTimer::new();
        let subject = phase_clock::component_subject(&prepared.component.id);
        let started = std::time::Instant::now();
        let manifest = match (
            prepared.artifact_path.as_deref(),
            prepared.canonical_release_artifact.as_ref(),
        ) {
            (Some(archive), Some(artifact)) => {
                // Already a coded error naming `release_artifact` and carrying
                // the offending archive; re-wrapping it would only re-flatten it.
                super::content_manifest::verify_archive_hash(archive, artifact)?;
                super::content_manifest::compare_archive(
                    archive,
                    &prepared.install_dir,
                    &ctx.client,
                    &exclusions,
                    Some(artifact),
                )
            }
            (Some(local_path), None) if local_path.is_dir() => super::content_manifest::compare(
                local_path,
                &prepared.install_dir,
                &ctx.client,
                &exclusions,
            ),
            _ => continue,
        };
        phase_clock::record(&mut timer, &subject, "preflight.manifest", started);
        if let Some(report) = phase_timings.get_mut(&prepared.component.id) {
            report.spans.extend(timer.into_report().spans);
        }
        if prepared.local_version == prepared.remote_version
            && !config.force
            && !(config.outdated && config.has_requested_refs())
            && manifest.status != "match"
            && manifest.status != "missing"
        {
            return Err(Error::validation_invalid_argument(
                "content_drift",
                format!(
                    "Refusing to overwrite '{}' at {} without a matching content manifest ({})",
                    prepared.component.id, prepared.install_dir, manifest.status
                ),
                None,
                Some(vec![
                    "Review the bounded content_manifest differences with `homeboy deploy --check` first".to_string(),
                    "Use the existing explicit --force --confirm-dangerous boundary only after that review".to_string(),
                ]),
            ));
        }
    }

    let mut deployed_refs = HashMap::new();
    let mut built_from_commits = HashMap::new();
    for prepared in prepared_deployments.iter() {
        let component = &prepared.component;
        let exact_ref_identity = exact_ref_identities.get(&component.id);
        let deployed_ref = if let Some(identity) = exact_ref_identity {
            Some(identity.requested_ref.clone())
        } else if let Some(target) = command_targets.get(&component.id) {
            Some(target.tag.clone())
        } else if let Some(artifact) = resolved_release_artifacts.get(&component.id) {
            Some(match artifact.commit.as_deref() {
                Some(commit) => format!("{} ({commit})", artifact.tag),
                None => artifact.tag.clone(),
            })
        } else if let Some(checkout) = tag_checkouts
            .iter()
            .find(|checkout| checkout.component_id == component.id)
        {
            Some(checkout.provenance_ref())
        } else if let Some(tag_ref) = materialized_tag_refs.get(&component.id) {
            Some(tag_ref.clone())
        } else if config.head {
            homeboy_core::engine::command::run_in_optional(
                &component.local_path,
                "git",
                &["rev-parse", "--abbrev-ref", "HEAD"],
            )
            .map(|branch| format!("{} (HEAD)", branch))
        } else {
            config
                .prepared_artifact
                .as_ref()
                .map(|prepared_artifact| prepared_artifact.tag.clone())
        };
        if let Some(deployed_ref) = deployed_ref {
            deployed_refs.insert(component.id.clone(), deployed_ref);
        }

        let built_from_commit = exact_ref_identity
            .map(|identity| identity.resolved_sha.clone())
            .or_else(|| {
                resolved_release_artifacts
                    .get(&component.id)
                    .and_then(|artifact| artifact.commit.clone())
            })
            .or_else(|| {
                tag_ref_checkouts
                    .iter()
                    .find(|checkout| checkout.component.id == component.id)
                    .map(|checkout| checkout.identity.resolved_sha.clone())
            })
            .or_else(|| {
                config
                    .prepared_artifact
                    .as_ref()
                    .map(|artifact| artifact.source_commit.clone())
            });
        if let Some(commit) = built_from_commit {
            built_from_commits.insert(component.id.clone(), commit);
        }
    }

    // In-place tag checkouts contend across project preparation. Payload bytes
    // are durable now, so restore the source before preparing the next target.
    if !tag_checkouts.is_empty() {
        restore_branches(&tag_checkouts);
    }

    Ok(PreparedDeployment::Apply(Box::new(
        PreparedDeploymentPlan {
            project,
            components,
            config: config.clone(),
            prepared_deployments,
            deployment_provenance,
            exact_ref_identities,
            deployed_refs,
            built_from_commits,
            _exact_ref_checkouts: exact_ref_checkouts,
            _tag_ref_checkouts: tag_ref_checkouts,
            extension_skipped: loaded.extension_skipped,
            phase_timings,
            release_failures,
        },
    )))
}

/// Decide whether an exact-ref `--outdated` candidate must be deployed.
///
/// Returns `(changed, reason)`. Read-only: it loads the local receipt and
/// compares the installed tree on the target, so it is safe to run for
/// several components concurrently.
fn outdated_selection_decision(
    data_root: &std::path::Path,
    project: &Project,
    prepared: &super::execution::PreparedComponentDeploy,
    client: &homeboy_core::server::SshClient,
) -> Result<(bool, &'static str)> {
    let exclusions = resolve_component_scope(&prepared.component, ScopeCommand::Deploy).exclude;
    if prepared.local_version != prepared.remote_version {
        return Ok((true, "remote version differs"));
    }
    if let Some(receipt) = super::receipt::load(
        data_root,
        project,
        &prepared.component.id,
        &prepared.install_dir,
        prepared.remote_version.as_deref().unwrap_or_default(),
        &exclusions,
    )? {
        let current = super::content_manifest::compare_saved_package_manifest(
            &receipt.manifest,
            &prepared.install_dir,
            client,
            &exclusions,
            receipt.provenance(),
        );
        let desired = prepared.package_manifest.as_ref();
        let changed = current.status != "match"
            || desired.is_some_and(|manifest| manifest.digest() != receipt.manifest.digest());
        return Ok((changed, "content digest differs"));
    }
    // A fresh controller or interrupted apply may have no receipt.
    // Compare the desired package directly rather than relying on
    // version text or a last-successful SHA marker.
    let changed = match prepared.package_manifest.as_ref() {
        Some(manifest) => {
            super::content_manifest::compare_saved_package_manifest(
                manifest,
                &prepared.install_dir,
                client,
                &exclusions,
                super::types::ContentManifestProvenance {
                    source: "requested-ref-package".to_string(),
                    artifact_name: None,
                    artifact_sha256: None,
                    artifact_tag: None,
                    artifact_commit: None,
                },
            )
            .status
                != "match"
        }
        None => true,
    };
    Ok((changed, "installed content differs from requested package"))
}

/// Verify a materialized detached source and prepare its build inputs, timing
/// each step on the component's timer.
fn prepare_materialized_source(
    timer: &mut PhaseTimer,
    checkout: &ExactRefCheckout,
    skip_deps_hydration: bool,
    reconstruct_package_artifacts: bool,
) -> Result<()> {
    let subject = phase_clock::component_subject(&checkout.component.id);
    phase_clock::time(timer, &subject, "source.verify", || checkout.verify())?;
    // Lookup before hydration: package cache hits need neither install state nor builds.
    if homeboy_core::extension::build::cache::content_key(&checkout.component)
        .as_deref()
        .is_some_and(|key| homeboy_core::extension::build::cache::restore(&checkout.component, key))
    {
        return Ok(());
    }
    phase_clock::time(timer, &subject, "source.dependencies", || {
        checkout.hydrate_dependencies(skip_deps_hydration)
    })?;
    if reconstruct_package_artifacts {
        phase_clock::time(timer, &subject, "source.package_inputs", || {
            checkout.reconstruct_package_artifacts()
        })?;
    }
    Ok(())
}

pub(super) fn apply_prepared_components(
    data_root: &std::path::Path,
    plan: PreparedDeploymentPlan,
    ctx: &RemoteProjectContext,
    base_path: &str,
    mut observation: Option<&mut DeployObservation>,
) -> Result<DeployOrchestrationResult> {
    let PreparedDeploymentPlan {
        project,
        components,
        config,
        mut prepared_deployments,
        deployment_provenance,
        exact_ref_identities,
        deployed_refs,
        built_from_commits,
        _exact_ref_checkouts,
        _tag_ref_checkouts,
        extension_skipped,
        mut phase_timings,
        release_failures,
    } = plan;

    // Apply dependencies before their dependents (homeboy#17899). A cycle fails
    // here, before the first remote write.
    order_prepared_deployments(&mut prepared_deployments.deployments, &project)?;

    // Execute deployments only after every component passed the local preflight.
    let mut results: Vec<ComponentDeployResult> = vec![];
    let mut succeeded: u32 = 0;
    let mut failed: u32 = 0;
    let mut deferred: u32 = 0;

    let mut pending = prepared_deployments
        .iter()
        .map(|prepared| {
            let install = crate::version_overrides::resolve_install_override(
                &prepared.component,
                &project,
                &prepared.install_dir,
                base_path,
                &ctx.client,
            );
            (prepared, install)
        })
        .peekable();
    while let Some((prepared, install)) = pending.next() {
        let component = &prepared.component;
        let mut batch_results = Vec::new();
        {
            // Preserve the sorted order across strategy boundaries; opaque
            // deploy commands cannot participate in the stage/activate protocol.
            let mut batch = Vec::new();
            if let Some(policy) = batch_policy(install.as_ref()) {
                batch.push((prepared, policy));
                while let Some(policy) = pending
                    .peek()
                    .and_then(|(_, install)| batch_policy(install.as_ref()))
                {
                    batch.push((pending.next().expect("peeked component").0, policy));
                }
            }
            if batch.len() > 1 {
                let invalidation = batch.iter().find_map(|(p, _)| {
                    invalidate_deploy_receipt(data_root, &project, p)
                        .err()
                        .map(|error| (&p.component.id, error))
                });
                let rows = if let Some((id, error)) = invalidation {
                    let reason = format!("Release batch did not switch: could not invalidate receipt for {id}: {error}");
                    batch
                        .iter()
                        .map(|(p, _)| {
                            ComponentDeployResult::failed(
                                &p.component,
                                base_path,
                                p.local_version.clone(),
                                p.remote_version.clone(),
                                reason.clone(),
                            )
                        })
                        .collect()
                } else {
                    apply_release_batch(
                        &batch,
                        ctx,
                        base_path,
                        &project,
                        observation.as_deref_mut(),
                    )
                };
                batch_results.extend(batch.iter().map(|(p, _)| *p).zip(rows));
            } else {
                let row = match invalidate_deploy_receipt(data_root, &project, prepared) {
                    Ok(()) => execute_preflighted_component_deploy(
                        prepared,
                        install.as_ref(),
                        ctx,
                        base_path,
                        &project,
                        observation.as_deref_mut(),
                    ),
                    Err(error) => ComponentDeployResult::failed(
                        component,
                        base_path,
                        prepared.local_version.clone(),
                        prepared.remote_version.clone(),
                        format!("unable to invalidate prior deployed-package receipt: {error}"),
                    ),
                };
                batch_results.push((prepared, row));
            }
        }
        for (prepared, mut result) in batch_results {
            let component = &prepared.component;
            result.warnings.extend(artifact_selection_evidence(
                &prepared.config,
                prepared.canonical_release_artifact.as_ref(),
            ));
            let mut timings = phase_timings.remove(&component.id).unwrap_or_default();
            timings
                .spans
                .extend(result.phase_timings.take().unwrap_or_default().spans);
            result = result.with_phase_timings(timings);
            result.content_key = prepared.build_key.clone();

            let exact_ref_identity = exact_ref_identities.get(&component.id);
            let deployed_ref = deployed_refs.get(&component.id).cloned();

            if let Some(ref git_ref) = deployed_ref {
                result = result.with_deployed_ref(git_ref.clone());
            }
            if let Some(identity) = exact_ref_identity {
                result = result.with_exact_ref_identity(
                    &identity.requested_ref,
                    &identity.resolved_sha,
                    &identity.source,
                    &identity.resolution_mode,
                );
            }
            if let Some(prepared_artifact) = config.prepared_artifact.clone() {
                result = result.with_prepared_artifact(prepared_artifact);
            }
            if let Some(evidence) = deployment_provenance.get(&component.id) {
                result = result.with_deployment_provenance(evidence.clone());
            }
            if result.status == "deployed" {
                // `prepared.remote_version` is the version observed before install;
                // the result's own `remote_version` now reports the installed one.
                result = result.with_deployment_log(
                    component,
                    prepared.remote_version.clone(),
                    prepared.artifact_path.as_deref(),
                );
            }

            // Attach explicit build provenance to every result, regardless of strategy.
            let mut build_provenance = prepared.build_provenance.clone();
            build_provenance.built_from_ref = deployed_ref;
            build_provenance.built_from_commit = built_from_commits.get(&component.id).cloned();
            result = result.with_build_provenance(build_provenance.clone());

            if result.status == "deployed" {
                if let (Some(manifest), Some(payload_sha256)) = (
                    prepared.package_manifest.clone(),
                    prepared.payload_sha256.clone(),
                ) {
                    let exclusions =
                        resolve_component_scope(component, ScopeCommand::Deploy).exclude;
                    let version = prepared.local_version.as_deref().unwrap_or_default();
                    if let Err(error) = super::receipt::write(
                        data_root,
                        super::receipt::ReceiptWrite {
                            project: &project,
                            component_id: &component.id,
                            target: &prepared.install_dir,
                            version,
                            manifest,
                            payload_sha256,
                            build_provenance,
                            exclusions,
                        },
                    ) {
                        result.status = "failed".to_string();
                        result.error = Some(format!(
                        "deployment completed but authoritative deployed-package receipt could not be persisted: {}",
                        super::content_manifest::diagnostic_text(&error)
                    ));
                    }
                }
            }

            if result.status == "deployed" {
                succeeded += 1;
            } else if result.status == "deferred" {
                deferred += 1;
            } else {
                failed += 1;
            }
            results.push(result);
        }
    }

    // Project-scoped `post:deploy:project` hook. Runs once per deploy
    // invocation, after the last component, only when something actually
    // deployed. Unlike `post:deploy` (resolved per component inside the loop
    // above), this event is declared only on the project and is never
    // resolved per component — see homeboy#14973 and the module docs on
    // `homeboy_core::engine::hooks`.
    let mut project_timer = PhaseTimer::new();
    let project_subject = format!("project={}", project.id);
    if succeeded > 0 {
        phase_clock::time(
            &mut project_timer,
            &project_subject,
            "project.hooks",
            || run_project_scoped_post_deploy_hook(ctx, &project),
        );
    }

    // Post-deploy front-end smoke check (opt-in, project-scoped). Runs only when
    // something actually deployed — a runtime-fataling release that returns 500
    // to fresh visitors should fail the deploy here so it gets rolled back
    // instead of sitting live. Catches runtime errors that a syntax-only
    // preflight structurally cannot. See homeboy#5471.
    if let Some(observation) = observation {
        observation.phase("verify", true)?;
    }
    if succeeded > 0 {
        let smoke = phase_clock::time(
            &mut project_timer,
            &project_subject,
            "project.smoke",
            || run_post_deploy_smoke(&project, &mut results),
        );
        if let Some(smoke) = smoke {
            if smoke {
                // Smoke failed and was not warn-only: flip every just-deployed
                // component to failed so the overall deploy exit code is non-zero
                // and the operator/automation treats it as a rollback candidate.
                for result in results.iter_mut() {
                    if result.status == "deployed" {
                        result.status = "failed".to_string();
                    }
                }
                failed += succeeded;
                succeeded = 0;
            }
        }
    }

    // Project-scoped steps run once for every deployed component; attribute
    // them to each so a component's timings cover its whole deploy.
    let project_spans = project_timer.into_report().spans;
    if !project_spans.is_empty() {
        for result in results.iter_mut() {
            if let Some(report) = result.phase_timings.as_mut() {
                report.spans.extend(project_spans.iter().cloned());
            }
        }
    }

    // Name every component load resolved out before this real deploy ever
    // touched it. Without this, a sweep that deployed two components and
    // could not resolve a third reported only the two it deployed — a
    // released version stayed live on the target for hours with the run
    // reporting unqualified success (Extra-Chill/extrachill-network#244).
    let skipped_results = extension_skipped_results(&extension_skipped, &project, base_path);
    let skipped = skipped_results.len() as u32 + deferred;
    results.extend(skipped_results);

    let mut result = DeployOrchestrationResult {
        results,
        summary: DeploySummary {
            total: succeeded + failed + skipped,
            succeeded,
            failed,
            skipped,
        },
        deploy_run_id: None,
    };
    append_release_failures(&mut result, release_failures);
    attach_version_sources(&mut result, &components);
    Ok(result)
}

fn invalidate_deploy_receipt(
    data_root: &std::path::Path,
    project: &Project,
    prepared: &PreparedComponentDeploy,
) -> std::result::Result<(), String> {
    if prepared.package_manifest.is_some() {
        super::receipt::invalidate(
            data_root,
            project,
            &prepared.component.id,
            &prepared.install_dir,
            prepared.local_version.as_deref().unwrap_or_default(),
        )
        .map_err(|error| super::content_manifest::diagnostic_text(&error))?;
    }
    Ok(())
}

fn append_release_failures(
    result: &mut DeployOrchestrationResult,
    failures: Vec<ComponentDeployResult>,
) {
    result.summary.failed += failures.len() as u32;
    result.summary.total += failures.len() as u32;
    result.results.extend(failures);
}

/// Order the apply set so no component is written before a dependency that
/// deploys in the same run. Dependencies are the project attachment's
/// `depends_on` merged with extension-inferred ones.
fn order_prepared_deployments(
    deployments: &mut Vec<super::execution::PreparedComponentDeploy>,
    project: &Project,
) -> Result<()> {
    if deployments.len() < 2 {
        return Ok(());
    }
    let nodes: Vec<super::deploy_order::OrderNode> = deployments
        .iter()
        .map(|prepared| {
            let component = &prepared.component;
            let mut depends_on: Vec<String> = project
                .components
                .iter()
                .find(|attachment| attachment.id == component.id)
                .and_then(|attachment| attachment.depends_on.clone())
                .unwrap_or_default();
            for inferred in prepared_deploy_dependencies(prepared) {
                if !depends_on.contains(&inferred) {
                    depends_on.push(inferred);
                }
            }
            super::deploy_order::OrderNode::new(
                &component.id,
                &[
                    component.local_path.as_str(),
                    component.remote_path.as_str(),
                    prepared.install_dir.as_str(),
                ],
                depends_on,
            )
        })
        .collect();
    if !nodes.iter().any(|node| {
        node.depends_on.iter().any(|dep| {
            nodes
                .iter()
                .any(|other| other.id != node.id && other.aliases.contains(dep.trim()))
        })
    }) {
        homeboy_core::log_status!("deploy", "Keeping planned apply order: no declared dependencies matched another component in this deploy");
    }
    if super::deploy_order::reorder(deployments, &nodes)? {
        homeboy_core::log_status!(
            "deploy",
            "apply order (dependencies first): {}",
            deployments
                .iter()
                .map(|prepared| prepared.component.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

/// Read dependencies from the shipped archive before falling back to the
/// checkout, which may be absent or at a different version than the artifact.
fn prepared_deploy_dependencies(prepared: &PreparedComponentDeploy) -> Vec<String> {
    use homeboy_core::component::deploy_dependencies::{
        infer_deploy_dependencies, infer_with_reader,
    };
    use std::io::Read;

    let component = &prepared.component;
    let slug = std::path::Path::new(&prepared.install_dir)
        .file_name()
        .and_then(|n| n.to_str());
    if let Some((slug, mut zip)) = slug.zip(
        prepared
            .artifact_path
            .as_ref()
            .filter(|path| path.extension().is_some_and(|ext| ext == "zip"))
            .and_then(|path| std::fs::File::open(path).ok())
            .and_then(|file| zip::ZipArchive::new(file).ok()),
    ) {
        let (dependencies, read_any) = infer_with_reader(component, slug, |relative| {
            let relative = relative.to_str()?.trim_start_matches("./");
            let nested = format!("{slug}/{relative}");
            let name = [nested.as_str(), relative]
                .into_iter()
                .find(|name| zip.file_names().any(|entry| entry == *name))?;
            // Dependency declarations are headers, not arbitrary ZIP payloads.
            let mut bytes = Vec::new();
            zip.by_name(name)
                .ok()?
                .take(65_536)
                .read_to_end(&mut bytes)
                .ok()?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        });
        if read_any {
            return dependencies;
        }
    }
    infer_deploy_dependencies(component)
}

fn attach_version_sources(result: &mut DeployOrchestrationResult, components: &[Component]) {
    for row in &mut result.results {
        let Some(component) = components.iter().find(|component| component.id == row.id) else {
            continue;
        };
        let local = row
            .local_version
            .as_ref()
            .and_then(|_| crate::types::local_version_source(component));
        let artifact = row
            .artifact_path
            .as_ref()
            .and(row.local_version.as_ref())
            .and_then(|_| crate::types::artifact_version_source(component));
        let remote = row.remote_version.as_ref().and_then(|_| {
            crate::types::local_version_source(component).map(|source| VersionSource {
                path: row
                    .remote_path
                    .as_ref()
                    .map(|path| format!("{}/{}", path.trim_end_matches('/'), source.file))
                    .unwrap_or(source.path),
                file: source.file,
            })
        });
        if local.is_some() || artifact.is_some() || remote.is_some() {
            row.version_sources = Some(VersionSources {
                local,
                artifact,
                remote,
            });
        }
    }
}

/// The version each component would deploy. A release-set pin owns the
/// version of its component; "latest" is never consulted for it.
fn deploy_local_versions(
    components: &[Component],
    config: &DeployConfig,
    command_targets: &crate::command_target::CommandTargets,
) -> HashMap<String, String> {
    components
        .iter()
        .filter_map(|component| {
            let version = match config.pinned_release_asset(&component.id) {
                Some(pin) => pin.version.clone(),
                None => command_targets
                    .get(&component.id)
                    .map(|target| target.version.clone())
                    .or_else(|| local_deploy_version(component)),
            };
            version.map(|version| (component.id.clone(), version))
        })
        .collect()
}

/// Resolve and verify reusable GitHub release assets for a deploy.
///
/// Release assets are immutable remote inputs: resolving them downloads the
/// bytes from GitHub (which can 404 or otherwise fail per component) so a real
/// deploy can reuse the same run-scoped bytes across every target.
///
/// Check mode consumes the same canonical release package selected for deploy
/// when it is available; a failed lookup remains unavailable evidence.
/// Unpinned outdated deploys report resolution failures per component.
fn resolve_release_artifacts_for_deploy(
    components: &[Component],
    project: &Project,
    config: &DeployConfig,
    release_artifacts: &mut ReleaseArtifactStore,
) -> Result<(
    HashMap<String, ReleaseArtifactLease>,
    HashMap<String, Error>,
)> {
    let partial = config.outdated && config.pinned_release_assets.is_empty();
    let release_sourced = partial && super::release_source::deploys_from_release(project, config);
    let mut resolved_release_artifacts: HashMap<String, ReleaseArtifactLease> = HashMap::new();
    let mut unavailable_canonical_packages = HashMap::new();

    for component in components {
        let pin = config.pinned_release_asset(&component.id);
        let requires_release =
            release_sourced && super::release_source::uses_release_package(component);
        // Plan-only dry runs normally download nothing, but must prove a
        // required or pinned release asset can actually be used.
        if config.dry_run && pin.is_none() && !requires_release {
            continue;
        }
        if config
            .prepared_artifact
            .as_ref()
            .is_some_and(|artifact| artifact.component_id == component.id)
        {
            continue;
        }
        let plan = release_artifact_plan(
            component,
            config,
            component.deploy_config().is_git_deploy(),
            component.is_file_component(),
        );
        if let (Some(_), ReleaseArtifactPlan::LocalBuild { reason }) = (pin, &plan) {
            return Err(Error::validation_invalid_argument(
                "release_set",
                format!(
                    "Component '{}' is pinned to a release asset but cannot deploy one: {reason}",
                    component.id
                ),
                Some(component.id.clone()),
                None,
            ));
        }
        if !requires_release && matches!(plan, ReleaseArtifactPlan::LocalBuild { .. }) {
            continue;
        }
        let artifact = match required_release_tag(component, plan).and_then(|tag| {
            resolve_planned_release_artifact(component, config, &tag, release_artifacts)
        }) {
            Ok(artifact) => artifact,
            Err(error) if config.pinned_release_assets.is_empty() && (config.check || partial) => {
                homeboy_core::log_status!(
                    "deploy",
                    "Canonical release package unavailable for '{}' ({error})",
                    component.id
                );
                unavailable_canonical_packages.insert(component.id.clone(), error);
                continue;
            }
            Err(error) => return Err(error),
        };
        if let Some(pin) = pin {
            pin.verify(&component.id, &artifact)?;
        }
        homeboy_core::log_status!(
            "deploy",
            "Verified release asset: tag={} name={} size={} sha256={} source={}",
            artifact.tag,
            artifact.name,
            artifact.size,
            artifact.sha256,
            artifact.url
        );
        resolved_release_artifacts.insert(component.id.clone(), artifact);
    }

    Ok((resolved_release_artifacts, unavailable_canonical_packages))
}

fn required_release_tag(component: &Component, plan: ReleaseArtifactPlan) -> Result<String> {
    match plan {
        ReleaseArtifactPlan::Reuse { tag, .. } => Ok(tag),
        ReleaseArtifactPlan::LocalBuild { reason } => Err(Error::invalid_argument_for(
            "deploy_source",
            reason,
            &component.id,
        )
        .with_hint("Refusing to fall back to local_build; use --tagged to request an explicit local tag build.")),
    }
}

fn validate_preflighted_component_identities(
    components: &[Component],
    config: &DeployConfig,
) -> Result<()> {
    for component in components {
        if let Some(prepared) = config
            .prepared_projection
            .as_ref()
            .and_then(|projection| projection.components.get(&component.id))
        {
            if component.local_path != prepared.local_path {
                return Err(Error::validation_invalid_argument(
                    "release_set",
                    format!(
                        "Project attachment for component '{}' changed after source projection; expected source '{}'.",
                        component.id, prepared.local_path
                    ),
                    None,
                    None,
                ));
            }
            continue;
        }
        let Some(expected_path) = config.preflighted_source_paths.get(&component.id) else {
            continue;
        };
        let actual_identity = component.canonical_attachment_identity().map_err(|error| {
            Error::internal_io(
                format!(
                    "Failed to encode effective component '{}': {error}",
                    component.id
                ),
                None,
            )
        })?;
        let expected_identity = config
            .preflighted_component_identities
            .get(&component.id)
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "release_set",
                    format!(
                        "Release-set preflight identity is missing for component '{}'",
                        component.id
                    ),
                    None,
                    None,
                )
            })?;
        if &component.local_path != expected_path || &actual_identity != expected_identity {
            return Err(Error::validation_invalid_argument(
                "release_set",
                format!(
                    "Project attachment for component '{}' changed after release-set preflight; expected source '{}'. Re-run the deploy so Homeboy can validate the current attachment.",
                    component.id, expected_path
                ),
                None,
                None,
            ));
        }
    }
    Ok(())
}

fn validate_supported_build_configs(components: &[Component]) -> Result<()> {
    for component in components {
        component.validate_supported_build_config()?;
    }

    Ok(())
}

fn validate_effective_remote_paths(
    components: &[Component],
    project: &Project,
    base_path: &str,
) -> Result<()> {
    for component in components {
        resolve_effective_remote_path(project, component, base_path)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration_tag_checkout::{
        checkout_deploy_tags, deploy_tag_for_version, restore_branches, TagCheckout,
    };
    use crate::planning::{load_project_components_with_projection, ExtensionSkippedComponent};
    use crate::types::DeployArtifactSource;
    use homeboy_core::component::ComponentScriptsConfig;
    use homeboy_core::project::ProjectComponentAttachment;
    use homeboy_core::test_support::with_isolated_home;
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;

    use super::modes::{extension_skipped_results, run_dry_run_mode};
    use super::preflight::{
        auto_pull_version_drift_message, check_uncommitted_changes, check_unreleased_commits,
        verify_expected_version,
    };

    fn selection_candidate(
        id: &str,
        install_dir: &Path,
        local_version: &str,
        remote_version: &str,
        package: Option<super::super::content_manifest::Manifest>,
    ) -> super::super::execution::PreparedComponentDeploy {
        super::super::execution::PreparedComponentDeploy {
            component: make_component(id, "."),
            config: super::super::types::DeployConfig::default(),
            install_dir: install_dir.to_string_lossy().into_owned(),
            local_version: Some(local_version.to_string()),
            remote_version: Some(remote_version.to_string()),
            build_exit_code: None,
            artifact_path: None,
            build_key: None,
            artifact_source: None,
            canonical_release_artifact: None,
            package_manifest: package,
            payload_sha256: None,
            build_provenance: super::super::types::BuildProvenance {
                source: super::super::types::BuildSource::DownloadedRelease,
                phase: super::super::types::BuildPhase::NotRun,
                build_ran: false,
                built_from_ref: None,
                built_from_commit: None,
                working_tree_dirty: None,
                artifact_identity: None,
            },
            cleanup_local_artifact: false,
            phase_timings: PhaseTimingReport::default(),
        }
    }

    fn zipped_package_manifest(
        dir: &Path,
        name: &str,
        files: &[(&str, &str)],
    ) -> super::super::content_manifest::Manifest {
        let path = dir.join(format!("{name}.zip"));
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).expect("zip"));
        for (file, contents) in files {
            zip.start_file(format!("{name}/{file}"), zip::write::FileOptions::default())
                .expect("zip entry");
            std::io::Write::write_all(&mut zip, contents.as_bytes()).expect("zip contents");
        }
        zip.finish().expect("finish zip");
        super::super::content_manifest::package_manifest(&path, &[]).expect("package manifest")
    }

    /// Exact-ref `--outdated` selection probes components concurrently; the
    /// decisions must be identical to a serial pass and stay in input order.
    #[test]
    fn concurrent_outdated_selection_matches_serial_decisions_in_order() {
        let temp = TempDir::new().expect("temp");
        let data_root = temp.path().join("data");
        std::fs::create_dir_all(&data_root).expect("data root");
        let packages = temp.path().join("packages");
        std::fs::create_dir_all(&packages).expect("packages");
        let project = Project {
            id: "extrachill".to_string(),
            ..Default::default()
        };
        let client = homeboy_core::server::SshClient {
            host: "local".to_string(),
            user: "test".to_string(),
            port: 22,
            identity_file: None,
            auth: None,
            is_local: true,
            env: Default::default(),
        };

        let mut candidates = Vec::new();
        let mut expected = Vec::new();
        for index in 0..12 {
            let name = format!("plugin-{index}");
            let installed = temp.path().join("installed").join(&name);
            std::fs::create_dir_all(&installed).expect("installed");
            std::fs::write(installed.join("plugin.php"), format!("release {index}"))
                .expect("installed file");
            let (candidate, decision) = match index % 4 {
                0 => (
                    selection_candidate(&name, &installed, "2.0.0", "1.0.0", None),
                    (true, "remote version differs"),
                ),
                1 => (
                    selection_candidate(
                        &name,
                        &installed,
                        "1.0.0",
                        "1.0.0",
                        Some(zipped_package_manifest(
                            &packages,
                            &name,
                            &[("plugin.php", &format!("release {index}"))],
                        )),
                    ),
                    (false, "installed content differs from requested package"),
                ),
                2 => (
                    selection_candidate(
                        &name,
                        &installed,
                        "1.0.0",
                        "1.0.0",
                        Some(zipped_package_manifest(
                            &packages,
                            &name,
                            &[("plugin.php", "changed without a version bump")],
                        )),
                    ),
                    (true, "installed content differs from requested package"),
                ),
                _ => (
                    selection_candidate(&name, &installed, "1.0.0", "1.0.0", None),
                    (true, "installed content differs from requested package"),
                ),
            };
            candidates.push(candidate);
            expected.push(decision);
        }

        let decide = |prepared: &super::super::execution::PreparedComponentDeploy| {
            outdated_selection_decision(&data_root, &project, prepared, &client)
                .expect("selection decision")
        };
        let serial = crate::parallel::map_bounded(candidates.iter().collect(), 1, decide);
        let concurrent = crate::parallel::map_bounded(candidates.iter().collect(), 6, decide);

        assert_eq!(serial, expected);
        assert_eq!(concurrent, serial);
    }

    #[cfg(unix)]
    #[test]
    fn release_sourced_outdated_preview_exports_current_and_planned_packages() {
        release_sourced_outdated_fixture(false);
    }

    #[cfg(unix)]
    #[test]
    fn release_sourced_outdated_isolates_missing_assets() {
        release_sourced_outdated_fixture(true);
    }

    #[cfg(unix)]
    fn release_sourced_outdated_fixture(missing_asset: bool) {
        with_isolated_home(|home| {
            let _cache = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_BUILD_CACHE_DIR",
                home.path().join("package-cache"),
            );
            let repo = TempDir::new().unwrap();
            run_git(repo.path(), &["init", "-q"]);
            run_git(
                repo.path(),
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/example/release-preview-fixture",
                ],
            );
            let installed = TempDir::new().unwrap();
            let ids = ["changed", "matching"];
            let mut digests = HashMap::new();
            let mut release_cases = String::new();
            let mut download_cases = String::new();
            for (index, id) in ids.into_iter().enumerate() {
                let source = repo.path().join(id);
                std::fs::create_dir(&source).unwrap();
                std::fs::write(source.join("plugin.php"), "Version: 9.0.0\n").unwrap();
                std::fs::write(
                    source.join("homeboy.json"),
                    serde_json::json!({
                        "id": id,
                        "remote_path": id,
                        "build_artifact": format!("build/{id}.zip"),
                        "extract_command": "unzip -o {{artifact}}",
                        "version_targets": [{"file": "plugin.php", "pattern": "Version: ([0-9.]+)"}]
                    })
                    .to_string(),
                )
                .unwrap();
                let remote = installed.path().join(id);
                std::fs::create_dir(&remote).unwrap();
                let version = if index == 0 || missing_asset {
                    "1.0.0"
                } else {
                    "2.0.0"
                };
                std::fs::write(remote.join("plugin.php"), format!("Version: {version}\n")).unwrap();
                let archive = home.path().join(format!("{id}.zip"));
                write_versioned_zip(&archive, "plugin.php", &format!("Version: 2.0.0\n{id}\n"));
                let digest = crate::sha256_file(&archive).unwrap();
                let mut metadata = serde_json::json!({
                    "tag_name": format!("{id}-v2.0.0"),
                    "draft": false, "prerelease": false,
                    "assets": [{"name": format!("{id}.zip"), "size": archive.metadata().unwrap().len(),
                        "digest": format!("sha256:{digest}"),
                        "url": format!("https://api.github.com/repos/example/release-preview-fixture/releases/assets/{index}")}]
                });
                if missing_asset && id == "matching" {
                    metadata["assets"] = serde_json::json!([]);
                }
                digests.insert(id, digest);
                release_cases.push_str(&format!(
                    "*/git/matching-refs/tags/{id}-v*) body='[{{\"ref\":\"refs/tags/{id}-v2.0.0\"}}]' ;;\n\
                     */releases/tags/{id}-v2.0.0) body='{metadata}' ;;\n"
                ));
                download_cases.push_str(&format!(
                    "*/releases/assets/{index}) cp '{}' \"$output\"; exit $? ;;\n",
                    archive.display()
                ));
            }
            let _github = crate::test_support::OfflineGithub::with_binaries(
                "#!/bin/sh\necho fixture-token\n",
                &format!(
                    r#"#!/bin/sh
cat >/dev/null
while [ "$#" -gt 0 ]; do
    case "$1" in -o) output="$2" ;; -w) status=1 ;; esac
    url="$1"
    shift
done
case "$url" in
{release_cases}
{download_cases}
*/git/ref/tags/*) body='{{"object":{{"type":"commit","sha":"0123456789abcdef0123456789abcdef01234567"}}}}' ;;
*) exit 22 ;;
esac
printf '%s' "$body"
if [ "$status" = 1 ]; then printf '\n200'; fi
"#
                ),
            );
            let mut project = project_with_component_dirs(&[
                ("changed", &repo.path().join("changed")),
                ("matching", &repo.path().join("matching")),
            ]);
            project.deploy_source = homeboy_core::project::ProjectDeploySource::Release;
            homeboy_core::project::save(&project).unwrap();
            let base = installed.path().to_str().unwrap();
            let ctx = RemoteProjectContext {
                project: project.clone(),
                server_id: "local".into(),
                server: serde_json::from_value(
                    serde_json::json!({"host": "localhost", "user": "test"}),
                )
                .unwrap(),
                client: crate::test_support::local_client(),
                base_path: Some(base.into()),
            };
            let data_root = homeboy_core::paths::homeboy_data().unwrap();
            let prepare = |dry_run| {
                prepare_components(
                    &data_root,
                    &DeployConfig {
                        outdated: true,
                        dry_run,
                        ..Default::default()
                    },
                    &project,
                    &ctx,
                    base,
                    &mut Default::default(),
                    None,
                )
                .expect("prepare deployment")
            };

            if missing_asset {
                // Exercise the public deploy entry point against a real local
                // install path, mocking only the GitHub metadata and download.
                let mut server = ctx.server.clone();
                server.id = ctx.server_id.clone();
                homeboy_core::server::save(&server).unwrap();
                project.server_id = Some(server.id);
                project.base_path = Some(base.into());
                homeboy_core::project::save(&project).unwrap();
                let config = DeployConfig {
                    outdated: true,
                    dry_run: true,
                    ..Default::default()
                };
                let preview = crate::run(&project.id, &config).expect("partial preview");
                assert_partial_release_result(&preview, "planned");
                assert!(crate::plan_release_set(&project.id, &config, &preview)
                    .unwrap_err()
                    .message
                    .contains("refusing to pin a partial selection"));

                let pinned = DeployConfig {
                    component_ids: ids.into_iter().map(String::from).collect(),
                    pinned_release_assets: ids
                        .into_iter()
                        .map(|id| {
                            (
                                id.to_string(),
                                crate::types::PinnedReleaseAsset {
                                    tag: format!("{id}-v2.0.0"),
                                    version: Some("2.0.0".into()),
                                    name: format!("{id}.zip"),
                                    sha256: digests[id].clone(),
                                },
                            )
                        })
                        .collect(),
                    ..Default::default()
                };
                let installed_content = |id: &str| {
                    std::fs::read_to_string(installed.path().join(id).join("plugin.php")).unwrap()
                };
                assert!(crate::run(&project.id, &pinned)
                    .unwrap_err()
                    .message
                    .contains("missing asset 'matching.zip'"));
                assert_eq!(installed_content("changed"), "Version: 1.0.0\n");
                let live = crate::run(
                    &project.id,
                    &DeployConfig {
                        dry_run: false,
                        ..config
                    },
                )
                .expect("partial deployment");
                assert_partial_release_result(&live, "deployed");
                assert_eq!(live.summary.succeeded, 1);
                assert_eq!(installed_content("changed"), "Version: 2.0.0\nchanged\n");
                assert_eq!(installed_content("matching"), "Version: 1.0.0\n");
                return;
            }

            for expected in [["planned", "current"], ["current", "current"]] {
                let PreparedDeployment::Complete(preview) = prepare(true) else {
                    panic!("dry run must not apply");
                };
                assert_eq!(preview.summary.total, 2);
                assert_eq!(preview.summary.succeeded, 0);
                assert_eq!(preview.summary.skipped, 0);
                assert_eq!(preview.exit_code(), 0);
                for ((row, id), status) in preview.results.iter().zip(ids).zip(expected) {
                    assert_eq!(row.id, id);
                    assert_eq!(row.status, status);
                    assert_eq!(row.local_version.as_deref(), Some("2.0.0"));
                    assert_eq!(row.deployed_ref, Some(format!("{id}-v2.0.0")));
                    assert_eq!(row.content_key.as_ref(), Some(&digests[id]));
                    let path = Path::new(row.artifact_path.as_deref().unwrap());
                    assert!(
                        path.is_absolute()
                            && path.starts_with(home.path().join("package-cache/deploy-preview"))
                    );
                    assert_eq!(crate::sha256_file(path).unwrap(), digests[id]);
                    assert!(row.skip_reason.is_none());
                }
                let pin = |preview| {
                    crate::release_set_pin::plan_release_set(
                        &project.id,
                        &DeployConfig {
                            outdated: true,
                            dry_run: true,
                            ..Default::default()
                        },
                        preview,
                    )
                };
                let release_set = pin(&preview).expect("pin only shipping packages");
                if expected[0] == "planned" {
                    assert_eq!(release_set.components.len(), 1);
                    assert_eq!(release_set.components[0].id, "changed");
                    assert_eq!(
                        release_set.components[0].artifact.as_ref().unwrap().sha256,
                        digests["changed"]
                    );
                    let mut stale = preview.clone();
                    stale.results[0].content_key = Some("0".repeat(64));
                    assert!(pin(&stale)
                        .unwrap_err()
                        .message
                        .contains("release bytes changed"));
                    assert_eq!(
                        std::fs::read_to_string(installed.path().join("changed/plugin.php"))
                            .unwrap(),
                        "Version: 1.0.0\n"
                    );
                    std::fs::write(
                        installed.path().join("changed/plugin.php"),
                        "Version: 2.0.0\n",
                    )
                    .unwrap();
                } else {
                    assert!(release_set.components.is_empty());
                }
            }
            let PreparedDeployment::Complete(noop) = prepare(false) else {
                panic!("all-current real deploy must be a no-op");
            };
            assert!(noop.results.is_empty());
            assert_eq!(noop.summary.total, 0);
            assert_eq!(noop.exit_code(), 0);
        });
    }

    #[cfg(unix)]
    fn assert_partial_release_result(result: &DeployOrchestrationResult, healthy_status: &str) {
        assert_eq!(result.summary.total, 2);
        assert_eq!(result.summary.failed, 1, "{:?}", result.results);
        assert_ne!(result.exit_code(), 0);
        assert_eq!(result.results.len(), 2);
        let healthy = result
            .results
            .iter()
            .find(|row| row.id == "changed")
            .unwrap();
        assert_eq!(healthy.status, healthy_status, "{healthy:?}");
        let failed = result
            .results
            .iter()
            .find(|row| row.id == "matching")
            .unwrap();
        assert_eq!(failed.status, "failed");
        let code = homeboy_core::error::ErrorCode::ValidationInvalidArgument.as_str();
        assert_eq!(failed.error_code.as_deref(), Some(code));
        assert_eq!(
            failed.artifact_source,
            Some(crate::types::DeployArtifactSource::ReleaseAsset)
        );
        assert!(failed.artifact_path.is_none());
        assert!(failed.build_exit_code.is_none());
        assert!(failed.warnings.iter().any(|warning| warning.contains(code)
            && warning.contains("matching-v2.0.0")
            && warning.contains("missing asset 'matching.zip'")
            && warning.contains("Refusing to fall back to local_build")));
    }

    #[test]
    fn exact_ref_outdated_preview_exports_both_packages_for_deploy() {
        with_isolated_home(|home| {
            let _cache = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_BUILD_CACHE_DIR",
                home.path().join("package-cache"),
            );
            let extension = home
                .path()
                .join(".config/homeboy/extensions/preview-packager");
            std::fs::create_dir_all(&extension).expect("extension directory");
            std::fs::write(extension.join("preview-packager.json"), r#"{"name":"preview-packager","version":"1.0.0","build":{"extension_script":"build.sh","artifact_pattern":"build/plugin.zip","cache":{"recipe":"preview-fixture"}}}"#).unwrap();
            std::fs::write(
                extension.join(".source-requested-ref"),
                format!("v{}", homeboy_product_identity::product_version()),
            )
            .unwrap();
            let build_log = extension.join("build.log");
            std::fs::write(
                extension.join("build.sh"),
                format!(
                    "mkdir -p build\nprintf 'build\\n' >> {}\ngit archive --format=zip --output=build/plugin.zip HEAD plugin.php\n",
                    homeboy_core::engine::shell::quote_path(&build_log.to_string_lossy())
                ),
            )
            .unwrap();

            let repo = TempDir::new().expect("source repository");
            run_git(repo.path(), &["init", "-q"]);
            run_git(repo.path(), &["config", "user.email", "test@example.com"]);
            run_git(repo.path(), &["config", "user.name", "Test"]);
            let installed = TempDir::new().expect("install root");
            for (id, remote_payload) in [
                ("changed", "Version: 1.0.0\n"),
                ("matching", "Version: 2.0.0\nmatching\n"),
            ] {
                let payload = format!("Version: 2.0.0\n{id}\n");
                let source = repo.path().join(id);
                std::fs::create_dir(&source).unwrap();
                let remote = installed.path().join(id);
                std::fs::create_dir(&remote).unwrap();
                std::fs::write(remote.join("plugin.php"), remote_payload).unwrap();
                std::fs::write(source.join("plugin.php"), payload).unwrap();
                std::fs::write(
                    source.join("homeboy.json"),
                    serde_json::json!({
                        "id": id,
                        "remote_path": id,
                        "extensions": {"preview-packager": {}},
                        "extract_command": "unzip -o {{artifact}}",
                        "version_targets": [{"file": "plugin.php", "pattern": "Version: ([0-9.]+)"}]
                    })
                    .to_string(),
                )
                .unwrap();
            }
            run_git(repo.path(), &["add", "."]);
            run_git(repo.path(), &["commit", "-qm", "requested packages"]);
            let sha = homeboy_test_support::git::output(repo.path(), &["rev-parse", "HEAD"]);
            // Force a disposable checkout without changing any component bytes.
            let untracked = repo.path().join("untracked.txt");
            std::fs::write(&untracked, "outside every component").unwrap();
            let project = project_with_component_dirs(&[
                ("changed", &repo.path().join("changed")),
                ("matching", &repo.path().join("matching")),
            ]);
            let base = installed.path().to_str().unwrap();
            let ctx = RemoteProjectContext {
                project: project.clone(),
                server_id: "local".into(),
                server: serde_json::from_value(
                    serde_json::json!({"host": "localhost", "user": "test"}),
                )
                .unwrap(),
                client: crate::test_support::local_client(),
                base_path: Some(base.into()),
            };
            let data_root = homeboy_core::paths::homeboy_data().unwrap();
            let mut config = DeployConfig {
                dry_run: true,
                outdated: true,
                requested_ref: Some(sha),
                ..Default::default()
            };
            let prepare =
                |config: &DeployConfig,
                 artifacts: &mut crate::preparation::DeploymentArtifactStore| {
                    prepare_components(&data_root, config, &project, &ctx, base, artifacts, None)
                        .expect("prepare deployment")
                };
            let preview = match prepare(&config, &mut Default::default()) {
                PreparedDeployment::Complete(result) => result,
                PreparedDeployment::Apply(_) => panic!("preview must not apply"),
            };
            assert_eq!(preview.summary.total, 2, "{:?}", preview.results);
            assert_eq!(preview.summary.skipped, 0);
            let json = serde_json::to_value(preview.results).unwrap();
            let rows = json.as_array().unwrap();
            let changed = rows.iter().find(|row| row["id"] == "changed").unwrap();
            let matching = rows.iter().find(|row| row["id"] == "matching").unwrap();
            for (row, status) in [(changed, "planned"), (matching, "current")] {
                assert_eq!(row["status"], status);
                let path = Path::new(row["artifact_path"].as_str().unwrap());
                assert!(path.is_absolute() && path.is_file(), "{}", path.display());
                assert_eq!(path.extension().unwrap(), "zip");
                let key = row["content_key"].as_str().expect("build content key");
                let cached = homeboy_core::extension::build::cache::directory()
                    .unwrap()
                    .join(key)
                    .join("package");
                assert_eq!(std::fs::read(path).unwrap(), std::fs::read(cached).unwrap());
            }
            assert_eq!(
                std::fs::read_to_string(installed.path().join("changed/plugin.php")).unwrap(),
                "Version: 1.0.0\n"
            );

            assert_eq!(
                std::fs::read_to_string(&build_log).unwrap(),
                "build\nbuild\n"
            );
            // The clean checkout now builds in place. Its preview must use the
            // same cache entries even though planning resolved the artifact paths.
            let local_package = repo.path().join("changed/build/plugin.zip");
            assert!(
                !local_package.exists(),
                "snapshot leaves the checkout untouched"
            );
            std::fs::remove_file(untracked).unwrap();
            let PreparedDeployment::Complete(in_place) = prepare(&config, &mut Default::default())
            else {
                panic!("preview must not apply");
            };
            assert!(
                local_package.is_file(),
                "the clean checkout is used in place"
            );
            let in_place = serde_json::to_value(in_place.results).unwrap();
            for row in rows {
                let local = in_place
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|local| local["id"] == row["id"])
                    .unwrap();
                assert_eq!(local["content_key"], row["content_key"]);
            }
            assert_eq!(
                std::fs::read_to_string(&build_log).unwrap(),
                "build\nbuild\n"
            );

            config.dry_run = false;
            let mut artifacts = crate::preparation::DeploymentArtifactStore::default();
            let PreparedDeployment::Apply(plan) = prepare(&config, &mut artifacts) else {
                panic!("real deploy must select the outdated component");
            };
            assert_eq!(plan.prepared_deployments.len(), 1);
            let upload = &plan.prepared_deployments[0];
            assert_eq!(upload.component.id, "changed");
            assert_eq!(upload.build_key.as_deref(), changed["content_key"].as_str());
            assert_eq!(
                std::fs::read_to_string(&build_log).unwrap(),
                "build\nbuild\n"
            );
            assert_eq!(
                std::fs::read(upload.artifact_path.as_ref().unwrap()).unwrap(),
                std::fs::read(changed["artifact_path"].as_str().unwrap()).unwrap()
            );
        });
    }

    fn make_component(id: &str, local_path: &str) -> Component {
        Component::new(id.to_string(), local_path.to_string(), String::new(), None)
    }

    fn artifact_component(id: &str, local_path: &str, artifact: &str) -> Component {
        let mut component = Component::new(
            id.to_string(),
            local_path.to_string(),
            format!("wp-content/plugins/{id}"),
            Some(artifact.to_string()),
        );
        component.extract_command = Some("unzip -o {artifact}".to_string());
        component
    }

    fn failing_build_artifact_component(id: &str, local_path: &str, artifact: &str) -> Component {
        let mut component = artifact_component(id, local_path, artifact);
        component.scripts = Some(ComponentScriptsConfig {
            build: vec![
                "mkdir -p .homeboy-build && printf artifact > .homeboy-build/plugin.zip && exit 42"
                    .to_string(),
            ],
            ..ComponentScriptsConfig::default()
        });
        component
    }

    fn base_deploy_config() -> DeployConfig {
        DeployConfig {
            ..Default::default()
        }
    }

    /// Install the real release provider for this test binary.
    ///
    /// `detect_tag_gap` resolves the latest component tag through the release
    /// provider registry, and that registry is only populated by the CLI at
    /// startup. In a `homeboy-release` lib test the `NoopProvider` returns
    /// `None`, so no tag gap is ever detected and every deploy guard passes
    /// vacuously — the negative assertions below could not fail for the right
    /// reason, and the positive one passed for the wrong one (#10126).
    ///
    /// Registration overwrites a mutex slot, so calling this from each test is
    /// safe under any thread count or ordering.
    fn with_release_provider() {
        crate::provider_impl::register();
    }

    fn init_repo_with_tag_gap(path: &Path) {
        let run = |args: &[&str]| homeboy_test_support::git::run(path, args);
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        run(&["commit", "--allow-empty", "-q", "-m", "release"]);
        run(&["tag", "v1.0.0"]);
        run(&["commit", "--allow-empty", "-q", "-m", "fix: next"]);
    }

    use homeboy_test_support::git::run as run_git;

    fn init_clean_repo(path: &Path) {
        let run = |args: &[&str]| homeboy_test_support::git::run(path, args);
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        run(&["commit", "--allow-empty", "-q", "-m", "init"]);
    }

    // Reproduces #9164: after `homeboy release` cleans the local build/ dir, a
    // normal (non-tagged) deploy that resolves a reusable release asset must
    // deploy that downloaded asset instead of demanding the cleaned local
    // build_artifact. The lease is provided (as `deploy_components` does after
    // verifying the asset), so preparation must consume it and never touch the
    // missing local zip.
    #[test]
    fn release_asset_deploy_consumes_downloaded_asset_after_local_build_cleanup() {
        with_isolated_home(|_| {
            let repo = TempDir::new().expect("repo");
            let root = repo.path();
            // A plugin whose header version matches the release tag, committed and
            // tagged, but with NO build/ artifact on disk (release cleanup removed it).
            std::fs::write(
                root.join("plugin.php"),
                "<?php\n/*\nPlugin Name: Sample\nVersion: 0.36.0\n*/\n",
            )
            .expect("plugin header");
            run_git(root, &["init", "-q"]);
            run_git(root, &["config", "user.email", "test@example.com"]);
            run_git(root, &["config", "user.name", "Test"]);
            run_git(root, &["add", "."]);
            run_git(root, &["commit", "-q", "-m", "release 0.36.0"]);
            run_git(root, &["tag", "v0.36.0"]);
            assert!(
                !root.join("build/plugin.zip").exists(),
                "local build artifact must be absent to model release cleanup"
            );

            // The verified, downloaded release asset (as resolved by deploy_components).
            let download_dir = homeboy_core::engine::temp::runtime_temp_dir("deploy-download")
                .expect("download dir");
            let asset_path = download_dir.join("plugin.zip");
            // A real (minimal) ZIP so the pre-deploy artifact inspection accepts it.
            {
                let file = std::fs::File::create(&asset_path).expect("asset file");
                let mut zip = zip::ZipWriter::new(file);
                let options = zip::write::FileOptions::default();
                zip.start_file("plugin.php", options).expect("zip entry");
                use std::io::Write as _;
                zip.write_all(b"<?php\n/*\nPlugin Name: Sample\nVersion: 0.36.0\n*/\n")
                    .expect("zip write");
                zip.finish().expect("zip finish");
            }
            let asset_bytes = std::fs::read(&asset_path).expect("asset bytes");
            let sha256 = crate::sha256_file(&asset_path).expect("sha");
            let lease = ReleaseArtifactLease::test_new(
                homeboy_core::git::release_download::ReleaseArtifact {
                    path: asset_path.clone(),
                    tag: "v0.36.0".to_string(),
                    commit: Some("deadbeef".to_string()),
                    url: "https://github.com/example/sample/releases/download/v0.36.0/plugin.zip"
                        .to_string(),
                    name: "plugin.zip".to_string(),
                    size: asset_bytes.len() as u64,
                    sha256: sha256.clone(),
                },
            )
            .expect("lease");

            let mut component =
                artifact_component("sample", &root.to_string_lossy(), "build/plugin.zip");
            component.remote_url = Some("https://github.com/example/sample".to_string());
            component.version_targets = Some(vec![homeboy_core::component::VersionTarget {
                file: "plugin.php".to_string(),
                pattern: Some("Version:\\s*([0-9.]+)".to_string()),
                artifact_path: None,
            }]);

            let mut config = base_deploy_config();
            config.component_ids = vec!["sample".to_string()];
            config.expected_version = Some("0.36.0".to_string());
            config.force = true;
            config.no_pull = true;

            let release_artifacts = HashMap::from([("sample".to_string(), lease.clone())]);
            let prepared = prepare_component_deployments(
                &[component],
                &config,
                &Project::default(),
                "/srv/site",
                &HashMap::from([("sample".to_string(), "0.36.0".to_string())]),
                &HashMap::from([("sample".to_string(), "0.35.0".to_string())]),
                &release_artifacts,
            )
            .expect("release-asset deploy must prepare from the downloaded asset");

            let artifact_path = prepared[0]
                .artifact_path
                .as_ref()
                .expect("prepared release-asset deploy must carry an artifact path");
            let deployed_bytes =
                std::fs::read(artifact_path).expect("prepared artifact bytes must be readable");
            assert_eq!(
                deployed_bytes, asset_bytes,
                "deploy must upload the downloaded release asset, not a local build"
            );
        });
    }

    #[test]
    fn deploy_modes_report_the_explicit_archive_version_source() {
        let component = Component {
            id: "wp-codebox".to_string(),
            local_path: "/source/wp-codebox".to_string(),
            build_artifact: Some("build/wp-codebox.zip".to_string()),
            version_targets: Some(vec![
                homeboy_core::component::VersionTarget {
                    file: "npm-shrinkwrap.json".to_string(),
                    pattern: None,
                    artifact_path: None,
                },
                homeboy_core::component::VersionTarget {
                    file: "wp-codebox.php".to_string(),
                    pattern: None,
                    artifact_path: Some("wp-codebox/wp-codebox.php".to_string()),
                },
            ]),
            ..Component::default()
        };
        let result_for = |status| {
            ComponentDeployResult::new(&component, "/srv/site")
                .with_status(status)
                .with_versions(Some("0.22.0".to_string()), None)
        };
        let mut result = DeployOrchestrationResult {
            results: vec![
                result_for("checked"),
                result_for("planned"),
                result_for("success"),
            ],
            summary: DeploySummary {
                total: 3,
                succeeded: 1,
                failed: 0,
                skipped: 0,
            },
            deploy_run_id: None,
        };

        attach_version_sources(&mut result, std::slice::from_ref(&component));

        for row in result.results {
            let source = row
                .version_sources
                .and_then(|sources| sources.artifact)
                .expect("artifact source");
            assert_eq!(source.file, "wp-codebox/wp-codebox.php");
            assert_eq!(source.path, "wp-codebox/wp-codebox.php");
        }
    }

    #[test]
    fn deploy_tag_for_version_formats_regular_release_tag() {
        let component = make_component("sample-plugin", "/tmp/not-a-git-repo");

        assert_eq!(
            deploy_tag_for_version(&component, "0.139.18").unwrap(),
            "v0.139.18"
        );
        assert_eq!(
            deploy_tag_for_version(&component, "v0.139.18").unwrap(),
            "v0.139.18"
        );
    }

    #[test]
    fn deploy_tag_for_version_formats_monorepo_release_tag() {
        let dir = TempDir::new().expect("temp dir");
        init_clean_repo(dir.path());
        let component_dir = dir.path().join("packages/plugin");
        std::fs::create_dir_all(&component_dir).expect("component dir");
        let component = make_component("plugin", &component_dir.to_string_lossy());

        assert_eq!(
            deploy_tag_for_version(&component, "1.2.3").unwrap(),
            "plugin-v1.2.3"
        );
    }

    #[test]
    fn check_uncommitted_changes_reports_non_git_local_path() {
        // A directory exists but is not a git repo — the error must say so clearly
        // instead of reporting "uncommitted changes". (#1141)
        let dir = TempDir::new().expect("temp dir");
        let component = make_component("test", &dir.path().to_string_lossy());

        let result = check_uncommitted_changes(&[component]);
        let err = result.expect_err("should fail for non-git local_path");
        let message = format!("{}", err);
        assert!(
            message.contains("not a git repository"),
            "error should identify the non-git local_path issue, got: {message}"
        );
        assert!(
            !message.contains("uncommitted changes"),
            "error must not conflate non-git with dirty git, got: {message}"
        );
    }

    fn write_component_manifest(dir: &Path, id: &str, build_command: Option<&str>) {
        let mut manifest = serde_json::json!({
            "id": id,
            "remote_path": format!("wp-content/plugins/{id}"),
            "build_artifact": "dist/plugin.zip"
        });

        if let Some(command) = build_command {
            manifest["build_command"] = serde_json::Value::String(command.to_string());
        }

        std::fs::write(dir.join("homeboy.json"), manifest.to_string()).expect("write manifest");
    }

    fn project_with_component_dirs(component_dirs: &[(&str, &Path)]) -> Project {
        Project {
            id: "site".to_string(),
            components: component_dirs
                .iter()
                .map(|(id, path)| ProjectComponentAttachment {
                    id: (*id).to_string(),
                    local_path: path.to_string_lossy().to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn targeted_deploy_validation_ignores_unrequested_invalid_component() {
        let selected = TempDir::new().expect("selected dir");
        let unrelated = TempDir::new().expect("unrelated dir");
        write_component_manifest(selected.path(), "selected", None);
        write_component_manifest(unrelated.path(), "unrelated", Some("npm run legacy-build"));

        let project = project_with_component_dirs(&[
            ("selected", selected.path()),
            ("unrelated", unrelated.path()),
        ]);
        let loaded = load_project_components_with_projection(
            &project,
            &["selected".to_string()],
            false,
            None,
        )
        .expect("targeted component load should ignore unrelated invalid config");

        assert_eq!(
            loaded
                .deployable
                .iter()
                .map(|component| component.id.as_str())
                .collect::<Vec<_>>(),
            vec!["selected"]
        );
        validate_supported_build_configs(&loaded.deployable)
            .expect("unrequested legacy build_command should not block targeted deploy");
    }

    #[test]
    fn targeted_deploy_validation_still_rejects_selected_invalid_component() {
        let selected = TempDir::new().expect("selected dir");
        let unrelated = TempDir::new().expect("unrelated dir");
        write_component_manifest(selected.path(), "selected", Some("npm run legacy-build"));
        write_component_manifest(unrelated.path(), "unrelated", None);

        let project = project_with_component_dirs(&[
            ("selected", selected.path()),
            ("unrelated", unrelated.path()),
        ]);
        let loaded = load_project_components_with_projection(
            &project,
            &["selected".to_string()],
            false,
            None,
        )
        .expect("targeted component load should include selected component");

        let err = validate_supported_build_configs(&loaded.deployable)
            .expect_err("selected legacy build_command should still fail targeted deploy");

        assert!(err.message.contains("unsupported legacy build_command"));
        assert_eq!(err.details["field"].as_str(), Some("build_command"));
    }

    // A check records unavailable canonical-package evidence without reverting
    // to unrelated source-tree bytes. Dry-run still resolves nothing. (#10253)
    #[cfg(unix)]
    #[test]
    fn check_tolerates_missing_canonical_package_and_dry_run_skips_resolution() {
        with_isolated_home(|_| {
            let _github = crate::test_support::OfflineGithub::not_found();
            // A component whose release plan is `Reuse` (github remote_url +
            // build_artifact + expected_version) but whose asset cannot resolve.
            let component = Component {
                id: "cli-binary".to_string(),
                remote_url: Some("https://github.com/example/does-not-exist".to_string()),
                build_artifact: Some("build/cli-binary.zip".to_string()),
                ..Default::default()
            };

            let mut check_config = base_deploy_config();
            check_config.check = true;
            check_config.expected_version = Some("9.9.9".to_string());
            let mut store = ReleaseArtifactStore::default();
            let (resolved, unavailable) = resolve_release_artifacts_for_deploy(
                std::slice::from_ref(&component),
                &Project::default(),
                &check_config,
                &mut store,
            )
            .expect("check mode must preserve canonical package evidence when missing");
            assert!(
                resolved.is_empty(),
                "missing canonical package must not produce a partial authority"
            );
            assert!(unavailable["cli-binary"].message.contains("release"));

            let mut dry_run_config = base_deploy_config();
            dry_run_config.dry_run = true;
            dry_run_config.expected_version = Some("9.9.9".to_string());
            let (resolved, unavailable) = resolve_release_artifacts_for_deploy(
                std::slice::from_ref(&component),
                &Project::default(),
                &dry_run_config,
                &mut store,
            )
            .expect("dry-run must not abort on release-asset resolution");
            assert!(
                resolved.is_empty(),
                "dry-run must resolve no release assets"
            );
            assert!(unavailable.is_empty());

            // A real deploy still resolves — and surfaces the failure loudly.
            let mut deploy_config = base_deploy_config();
            deploy_config.expected_version = Some("9.9.9".to_string());
            let err = resolve_release_artifacts_for_deploy(
                &[component],
                &Project::default(),
                &deploy_config,
                &mut store,
            )
            .expect_err("a real deploy must still fail on an unresolvable release asset");
            assert_eq!(err.details["field"].as_str(), Some("github"));
            assert!(err.details["artifact_candidates"][1]
                .as_str()
                .is_some_and(|reason| reason.contains("no fallback")));
        });
    }

    #[test]
    fn validate_effective_remote_paths_rejects_an_unresolvable_remote_path() {
        // A component whose remote path cannot be resolved (empty, no root rule)
        // makes the pre-mutation guard fail closed. Read-only modes gate this
        // guard off so a project status probe is not aborted by it. (#8190)
        let component = Component {
            id: "cli-binary".to_string(),
            remote_path: String::new(),
            ..Default::default()
        };
        let project = Project {
            id: "site".to_string(),
            ..Default::default()
        };

        let err = validate_effective_remote_paths(&[component], &project, "/var/www/site")
            .expect_err("an unresolvable remote path must fail the pre-mutation guard");
        assert!(
            err.message.contains("Path cannot be empty"),
            "expected empty-path rejection, got: {}",
            err.message
        );
    }

    /// Write a component manifest that declares a (missing) required extension.
    ///
    /// Deliberately has no explicit `build_artifact` override: the artifact
    /// pattern must come from the missing extension, so resolution genuinely
    /// depends on it being installed (#244) — with an explicit override
    /// present, `resolve_artifact` never even looks at `extensions` and the
    /// missing extension would be irrelevant to this component's deploy.
    fn write_component_manifest_with_extension(dir: &Path, id: &str, extension_id: &str) {
        let manifest = serde_json::json!({
            "id": id,
            "remote_path": format!("wp-content/plugins/{id}"),
            "extensions": { extension_id: {} },
        });
        std::fs::write(dir.join("homeboy.json"), manifest.to_string()).expect("write manifest");
    }

    #[test]
    fn check_mode_skips_component_with_missing_extension_instead_of_aborting() {
        with_isolated_home(|_| {
            let gated = TempDir::new().expect("gated dir");
            let wp = TempDir::new().expect("wp dir");
            // One component requires an uninstalled extension; the other is a plain
            // deployable WP component the operator actually cares about.
            write_component_manifest_with_extension(
                gated.path(),
                "gated",
                "nonexistent-extension-xyz789",
            );
            write_component_manifest(wp.path(), "wp", None);

            let project =
                project_with_component_dirs(&[("gated", gated.path()), ("wp", wp.path())]);

            // --all --check: requested_ids empty, check = true.
            let loaded = load_project_components_with_projection(&project, &[], true, None)
                .expect("check mode must not hard-fail on missing extension");

            // The WP component is still deployable/inspectable.
            assert_eq!(
                loaded
                    .deployable
                    .iter()
                    .map(|c| c.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["wp"]
            );

            // The extension-gated component is recorded with a reason, not dropped silently.
            assert_eq!(loaded.extension_skipped.len(), 1);
            let skip = &loaded.extension_skipped[0];
            assert_eq!(skip.id, "gated");
            assert!(
                skip.reason.contains("nonexistent-extension-xyz789"),
                "reason should name the missing extension, got: {}",
                skip.reason
            );
        });
    }

    /// A stale attachment (the checkout was moved or deleted) must not blind the
    /// operator to every other component in a read-only project-wide check (#12214).
    #[test]
    fn check_mode_skips_component_with_absent_local_path_instead_of_aborting() {
        with_isolated_home(|_| {
            let present = TempDir::new().expect("present dir");
            write_component_manifest(present.path(), "present", None);
            let absent = present.path().join("deleted-checkout");

            let project = project_with_component_dirs(&[
                ("absent", absent.as_path()),
                ("present", present.path()),
            ]);

            // --all --check: requested_ids empty, check = true.
            let loaded = load_project_components_with_projection(&project, &[], true, None)
                .expect("check mode must not hard-fail on an absent local_path");

            // Every component with a valid checkout is still checked.
            assert_eq!(
                loaded
                    .deployable
                    .iter()
                    .map(|c| c.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["present"]
            );

            // The absent one is a scoped finding carrying the remedy, not a silent drop.
            assert_eq!(loaded.extension_skipped.len(), 1);
            let skip = &loaded.extension_skipped[0];
            assert_eq!(skip.id, "absent");
            assert!(
                skip.reason.contains("does not exist") && skip.reason.contains("attach-path"),
                "reason should name the missing checkout and its remedy, got: {}",
                skip.reason
            );
        });
    }

    /// The absent-checkout skip is scoped to the read-only path: a real deploy
    /// must still fail closed rather than deploy from a path that does not exist.
    #[test]
    fn non_check_mode_still_hard_fails_on_absent_local_path() {
        with_isolated_home(|_| {
            let present = TempDir::new().expect("present dir");
            write_component_manifest(present.path(), "present", None);
            let absent = present.path().join("deleted-checkout");

            let project = project_with_component_dirs(&[
                ("absent", absent.as_path()),
                ("present", present.path()),
            ]);

            let err = match load_project_components_with_projection(&project, &[], false, None) {
                Ok(_) => panic!("non-check mode must hard-fail on an absent local_path"),
                Err(err) => err,
            };

            assert_eq!(err.code.as_str(), "validation.invalid_argument");
            assert!(err.message.contains("missing local_path"));
        });
    }

    #[test]
    fn non_check_mode_still_hard_fails_on_missing_extension() {
        with_isolated_home(|_| {
            let gated = TempDir::new().expect("gated dir");
            write_component_manifest_with_extension(
                gated.path(),
                "gated",
                "nonexistent-extension-xyz789",
            );

            let project = project_with_component_dirs(&[("gated", gated.path())]);

            // --all (deploy, not check): a missing extension must still abort.
            let err = match load_project_components_with_projection(&project, &[], false, None) {
                Ok(_) => panic!("non-check mode must hard-fail on missing extension"),
                Err(err) => err,
            };

            assert_eq!(err.code, homeboy_core::error::ErrorCode::ExtensionNotFound);
            assert!(err.message.contains("nonexistent-extension-xyz789"));
        });
    }

    #[test]
    fn extension_skipped_results_report_skipped_status_with_reason() {
        let project = Project {
            id: "site".to_string(),
            ..Default::default()
        };
        let skipped = vec![ExtensionSkippedComponent {
            id: "gated".to_string(),
            skip_reason: crate::types::SkipReason::Misconfigured,
            reason: "missing extension rust".to_string(),
        }];

        let results = extension_skipped_results(&skipped, &project, "/var/www/site");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "gated");
        assert_eq!(results[0].status, "skipped");
        assert_eq!(
            results[0].skip_reason,
            Some(crate::types::SkipReason::Misconfigured)
        );
        assert_eq!(
            results[0].skip_detail.as_deref(),
            Some("missing extension rust")
        );
        assert!(results[0]
            .warnings
            .iter()
            .any(|w| w.contains("missing extension rust")));
    }

    /// Reproduces Extra-Chill/extrachill-network#244 end to end through the
    /// real `--outdated` sweep pipeline: `prepare_components` then
    /// `apply_prepared_components`, exactly as `homeboy_deploy::run` chains
    /// them for a live deploy.
    ///
    /// The project has two attached components. `gated` cannot be resolved
    /// on this host (its `homeboy.json` declares an extension nobody
    /// installed) and must never build or deploy. `deployable` is a real
    /// git-deploy component pointed at an actual local git checkout —
    /// `is_local: true` on the `SshClient` fixture makes every "remote" git
    /// command in `deploy_via_git` run against real files on this machine, so
    /// this exercises the genuine deploy path, not a stand-in for it.
    ///
    /// Before this fix, `load_project_components_with_projection` correctly
    /// recorded `gated` in `extension_skipped` (`check` is `true` here
    /// because `--outdated` shares `--check`'s report-and-skip contract —
    /// see `prepare_components`, line ~89), but `PreparedDeploymentPlan`
    /// never carried that list forward, so `apply_prepared_components`
    /// deployed `deployable`, reported `summary.skipped == 0`, and `gated`
    /// was simply absent from `results` — success with 0 skipped and 0
    /// failed while a component silently never deployed. This test fails on
    /// pre-fix code because `results` has only one entry and
    /// `summary.skipped == 0`.
    #[test]
    fn outdated_sweep_reports_unresolvable_component_instead_of_dropping_it() {
        with_isolated_home(|_| {
            // `gated`: a project attachment this host cannot resolve at all —
            // the same bucket a missing "nodejs" extension or an
            // `Invalid argument 'components.local_path'` failure land in.
            let gated = TempDir::new().expect("gated dir");
            write_component_manifest_with_extension(
                gated.path(),
                "gated",
                "nonexistent-extension-xyz789",
            );

            // `deployable`: a real git-deploy component that is genuinely
            // outdated, so `--outdated` selects it the same way it would
            // select a real released version bump. `source` is the
            // registered checkout; `install_dir` is a separate real clone of
            // it — released version 1.0.0 — standing in for the live remote
            // target, so `deploy_via_git` has a genuine `origin` remote to
            // fetch/checkout/pull against, and the local checkout is bumped
            // to 1.1.0 afterward so the sweep has real, comparable versions
            // to act on instead of two indistinguishable trees.
            let source = TempDir::new().expect("source repo");
            run_git(source.path(), &["init", "-q"]);
            run_git(source.path(), &["checkout", "-q", "-b", "main"]);
            run_git(source.path(), &["config", "user.email", "test@example.com"]);
            run_git(source.path(), &["config", "user.name", "Test"]);
            std::fs::write(
                source.path().join("plugin.php"),
                "<?php\n/*\nVersion: 1.0.0\n*/\n",
            )
            .expect("write source file at v1.0.0");
            run_git(source.path(), &["add", "."]);
            run_git(source.path(), &["commit", "-q", "-m", "release 1.0.0"]);

            let install_root = TempDir::new().expect("install root");
            let install_dir = install_root.path().join("deployable-install");
            run_git(
                install_root.path(),
                &[
                    "clone",
                    "-q",
                    &source.path().to_string_lossy(),
                    &install_dir.to_string_lossy(),
                ],
            );

            // The install target is now pinned at 1.0.0. Advance the source
            // past it so the sweep has a real, comparable version delta —
            // exactly the shape of extrachill-community releasing 1.27.1
            // while the target still served 1.27.0.
            std::fs::write(
                source.path().join("plugin.php"),
                "<?php\n/*\nVersion: 1.1.0\n*/\n",
            )
            .expect("write source file at v1.1.0");
            std::fs::write(
                source.path().join("CHANGELOG.md"),
                "# Changelog\n\n## [1.1.0] - 2026-01-02\n### Added\n- outdated sweep support\n\n## [1.0.0] - 2026-01-01\n### Added\n- initial release\n",
            )
            .expect("write changelog");
            run_git(source.path(), &["add", "CHANGELOG.md"]);
            run_git(source.path(), &["commit", "-q", "-am", "release 1.1.0"]);

            // `homeboy.json` is read directly off disk by portable discovery,
            // not through git, so it does not need to be committed.
            let manifest = serde_json::json!({
                "id": "deployable",
                "remote_path": install_dir.to_string_lossy(),
                "deploy_strategy": "git",
                "git_deploy": { "remote": "origin", "branch": "main" },
                "version_targets": [{
                    "file": "plugin.php",
                    "pattern": "Version:\\s*([0-9.]+)",
                }],
            });
            std::fs::write(source.path().join("homeboy.json"), manifest.to_string())
                .expect("write deployable manifest");

            let project = project_with_component_dirs(&[
                ("gated", gated.path()),
                ("deployable", source.path()),
            ]);

            let base_path = install_root
                .path()
                .join("unused-base-path")
                .to_string_lossy()
                .to_string();
            let ctx = RemoteProjectContext {
                project: project.clone(),
                server_id: "test-server".to_string(),
                server: homeboy_core::server::Server {
                    id: "test-server".to_string(),
                    aliases: Vec::new(),
                    host: "localhost".to_string(),
                    user: "test".to_string(),
                    port: 22,
                    identity_file: None,
                    kind: None,
                    auth: None,
                    env: HashMap::new(),
                    runner: None,
                },
                client: crate::test_support::local_client(),
                base_path: Some(base_path.clone()),
            };

            // The real config an unattended `--outdated` poll runs with:
            // `--outdated` alone, no `--check`, no targeted component_ids.
            let config = DeployConfig {
                outdated: true,
                skip_build: true,
                no_pull: true,
                // The manifest lives next to the source but is not committed
                // (portable discovery reads it straight off disk), which
                // otherwise trips the dirty-worktree gate. Project policy is
                // `None` here, so `--force` bypasses only that gate, not a
                // provenance guard.
                force: true,
                ..Default::default()
            };

            let data_root = homeboy_core::paths::homeboy_data().expect("data root");
            let mut artifacts = crate::preparation::DeploymentArtifactStore::default();

            let deployment = prepare_components(
                &data_root,
                &config,
                &project,
                &ctx,
                &base_path,
                &mut artifacts,
                None,
            )
            .expect(
                "the sweep must resolve 'deployable' and defer 'gated' rather than hard-failing",
            );

            let plan = match deployment {
                PreparedDeployment::Apply(plan) => plan,
                PreparedDeployment::Complete(result) => panic!(
                    "expected an Apply plan for the resolvable component, got a short-circuited \
                     Complete result: {:?}",
                    result.summary
                ),
            };

            let result = apply_prepared_components(&data_root, *plan, &ctx, &base_path, None)
                .expect("apply must succeed for the one real, resolvable component");

            // The deployable component actually deployed — this is a real
            // sweep doing real work, not a no-op.
            assert_eq!(
                result.summary.succeeded, 1,
                "the resolvable component must actually deploy: {:?}",
                result.results
            );
            assert_eq!(
                result.summary.failed, 0,
                "no component should fail: {:?}",
                result.results
            );

            // The behavioral assertion this bug is about: the unresolvable
            // component must be named in the result with a reason, and the
            // summary must not claim unqualified success.
            assert_eq!(
                result.summary.skipped, 1,
                "the unresolvable component must be counted as skipped, not dropped: {:?}",
                result.results
            );
            assert_eq!(result.summary.total, 2);

            let deployed = result
                .results
                .iter()
                .find(|r| r.id == "deployable")
                .expect("deployable's result must be present");
            assert_eq!(deployed.status, "deployed");
            // The result keeps the version it started from even though
            // `remote_version` now reports the installed one (#20468).
            assert_eq!(deployed.remote_version.as_deref(), Some("1.1.0"));
            assert_eq!(deployed.previous_version.as_deref(), Some("1.0.0"));
            let evidence = serde_json::to_value(deployed).expect("serialize deployed result");
            assert_eq!(
                evidence["changes"],
                serde_json::json!([{
                    "version": "1.1.0",
                    "type": "Added",
                    "text": "outdated sweep support",
                }])
            );

            let skipped = result
                .results
                .iter()
                .find(|r| r.id == "gated")
                .unwrap_or_else(|| {
                    panic!(
                        "'gated' must appear in the sweep result with a reason, not be silently \
                         dropped — this is the exact shape of Extra-Chill/extrachill-network#244. \
                         Got results: {:?}",
                        result.results
                    )
                });
            assert_eq!(skipped.status, "skipped");
            assert!(
                skipped
                    .warnings
                    .iter()
                    .any(|w| w.contains("nonexistent-extension-xyz789")),
                "the skip reason must name what made it unresolvable, got: {:?}",
                skipped.warnings
            );
        });
    }

    /// Reproduces the false positive from Extra-Chill/extrachill-network#244
    /// end to end through the real sweep pipeline: `prepare_components` then
    /// `apply_prepared_components`, exactly as `homeboy_deploy::run` chains
    /// them for a live deploy.
    ///
    /// `plugin` declares two extensions: `fixture-wp` (installed, declares
    /// `build.artifact_pattern` — the one actually consulted, standing in for
    /// the real `wordpress` extension) and `fixture-toolchain-xyz789` (never
    /// installed, standing in for `nodejs` — a build/test toolchain the
    /// deploy never touches). The artifact bytes already exist on disk,
    /// standing in for a downloaded GitHub Release asset; `skip_build: true`
    /// is the in-process equivalent of the real pipeline's release-asset
    /// short-circuit, which skips `build::build_component` entirely when a
    /// release asset is reused (`execution/prepare.rs`) — in neither case
    /// does anything ever consult `fixture-toolchain-xyz789`.
    ///
    /// Before the fix, `validate_required_extensions` ran unconditionally
    /// over every declared extension before artifact resolution ever got a
    /// chance to prove it unnecessary, so this component was skipped with
    /// "missing extension fixture-toolchain-xyz789" despite being fully
    /// resolvable and deliverable. This test fails on pre-fix code with the
    /// component landing in `extension_skipped` / `summary.skipped == 1`
    /// instead of actually deploying.
    #[test]
    fn sweep_deploys_component_whose_artifact_resolves_without_an_uninstalled_toolchain_extension()
    {
        with_isolated_home(|home| {
            // `fixture-wp`: the one extension actually consulted for this
            // component's artifact. It must be installed for resolution to
            // work at all — proving this test isn't just "extensions are
            // never checked".
            let extension_dir = home.path().join(".config/homeboy/extensions/fixture-wp");
            std::fs::create_dir_all(&extension_dir).expect("extension dir");
            std::fs::write(
                extension_dir.join("fixture-wp.json"),
                r#"{"name":"fixture-wp","version":"1.0.0","build":{"artifact_pattern":"build/{component_id}"}}"#,
            )
            .expect("fixture-wp manifest");

            let component_dir = TempDir::new().expect("component dir");
            let install_root = TempDir::new().expect("install root");
            let install_dir = install_root.path().join("plugin-install");

            let manifest = serde_json::json!({
                "id": "plugin",
                "remote_path": install_dir.to_string_lossy(),
                "extensions": {
                    "fixture-wp": {},
                    "fixture-toolchain-xyz789": {},
                },
            });
            std::fs::write(
                component_dir.path().join("homeboy.json"),
                manifest.to_string(),
            )
            .expect("write component manifest");

            // The artifact bytes already exist on disk. A directory artifact
            // (not a `.zip`) keeps this test on the plain rsync upload path
            // and out of extract-command territory, which is orthogonal to
            // this bug.
            let artifact_dir = component_dir.path().join("build/plugin");
            std::fs::create_dir_all(&artifact_dir).expect("artifact dir");
            std::fs::write(artifact_dir.join("plugin.php"), "<?php\n// v1\n")
                .expect("artifact payload");

            let project = project_with_component_dirs(&[("plugin", component_dir.path())]);
            let base_path = install_root
                .path()
                .join("unused-base-path")
                .to_string_lossy()
                .to_string();

            let ctx = RemoteProjectContext {
                project: project.clone(),
                server_id: "test-server".to_string(),
                server: homeboy_core::server::Server {
                    id: "test-server".to_string(),
                    aliases: Vec::new(),
                    host: "localhost".to_string(),
                    user: "test".to_string(),
                    port: 22,
                    identity_file: None,
                    kind: None,
                    auth: None,
                    env: HashMap::new(),
                    runner: None,
                },
                client: crate::test_support::local_client(),
                base_path: Some(base_path.clone()),
            };

            // A plain full sweep (`--all`), no `--check`, no targeted
            // component_ids. `skip_build` mirrors the real pipeline's
            // release-asset reuse, which also skips `build::build_component`
            // entirely.
            let config = DeployConfig {
                all: true,
                skip_build: true,
                no_pull: true,
                force: true,
                ..Default::default()
            };

            let data_root = homeboy_core::paths::homeboy_data().expect("data root");
            let mut artifacts = crate::preparation::DeploymentArtifactStore::default();

            let deployment = prepare_components(
                &data_root,
                &config,
                &project,
                &ctx,
                &base_path,
                &mut artifacts,
                None,
            )
            .expect(
                "the sweep must resolve and plan 'plugin' despite the uninstalled toolchain \
                 extension",
            );

            let plan = match deployment {
                PreparedDeployment::Apply(plan) => plan,
                PreparedDeployment::Complete(result) => panic!(
                    "expected an Apply plan — the component must not be skipped: {:?}",
                    result.summary
                ),
            };

            let result = apply_prepared_components(&data_root, *plan, &ctx, &base_path, None)
                .expect("apply must succeed");

            assert_eq!(
                result.summary.succeeded, 1,
                "the component must actually deploy despite the uninstalled toolchain \
                 extension: {:?}",
                result.results
            );
            assert_eq!(result.summary.skipped, 0, "{:?}", result.results);
            assert_eq!(result.summary.failed, 0, "{:?}", result.results);

            let deployed_file = install_dir.join("plugin.php");
            assert!(
                deployed_file.exists(),
                "artifact bytes must actually land on the target: {}",
                deployed_file.display()
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn deploy_release_batch_stages_every_plugin_then_switches_provider_first() {
        use std::io::Write;
        with_isolated_home(|home| {
            let root = home.path();
            let plugins = root.join("plugins");
            let live = |id: &str| plugins.join(id);
            let trace = root.join("trace");
            let fail_stage = root.join("fail-stage");
            let extension_dir = root.join(".config/homeboy/extensions/batch-fixture");
            std::fs::create_dir_all(&extension_dir).unwrap();
            let stage_check = format!(
                "test \"$(cat {}/version)\" = old && test \"$(cat {}/version)\" = old && \
                 echo 'stage {slug}' >> {} && \
                 {{ [ '{slug}' != 'consumer' ] || [ ! -f {} ]; }}",
                live("provider").display(),
                live("consumer").display(),
                trace.display(),
                fail_stage.display(),
                slug = "{{targetBasename}}",
            );
            let after_switch = format!(
                "test \"$(cat {}/version)\" = 2.0.0 && test \"$(cat {}/version)\" = 1.0.0 && \
                 echo 'refresh {slug}' >> {}",
                live("provider").display(),
                live("consumer").display(),
                trace.display(),
                slug = "{{targetBasename}}",
            );
            std::fs::write(extension_dir.join("batch-fixture.json"), serde_json::json!({
                "name": "batch-fixture", "version": "1.0.0", "deploy": {
                    "dependency_inference": [{"file":"{{id}}.php", "pattern":"Requires Plugins: ([^\\n]+)"}],
                    "archive_install": [{
                        "path_pattern": format!("{}/", plugins.display()),
                        "staging_path": root.join("uploads"),
                        "root_must_match_target_basename": true,
                        "required_header": {"file_glob": "*.php", "contains": "Version:"},
                        "skip_permissions_fix": true,
                        "after_switch_command": after_switch,
                        "release_layout": {"precondition_command": stage_check}
                    }]
                }
            }).to_string()).unwrap();

            let mut paths = Vec::new();
            for (id, version) in [("consumer", "1.0.0"), ("provider", "2.0.0")] {
                let source = root.join(id);
                std::fs::create_dir_all(&source).unwrap();
                let previous = plugins.join(format!("previous-{id}"));
                std::fs::create_dir_all(&previous).unwrap();
                std::fs::write(previous.join("version"), "old").unwrap();
                std::os::unix::fs::symlink(&previous, live(id)).unwrap();
                let deps = if id == "consumer" {
                    "Requires Plugins: provider\n"
                } else {
                    ""
                };
                let header = format!("<?php\nVersion: {version}\n{deps}");
                // The dependency is shipped in the ZIP only; the checkout cannot supply it.
                std::fs::write(
                    source.join(format!("{id}.php")),
                    format!("<?php\nVersion: {version}\n"),
                )
                .unwrap();
                let mut zip =
                    zip::ZipWriter::new(std::fs::File::create(source.join("plugin.zip")).unwrap());
                for (file, contents) in [
                    ("version".to_string(), version),
                    (format!("{id}.php"), &header),
                ] {
                    zip.start_file(format!("{id}/{file}"), zip::write::FileOptions::default())
                        .unwrap();
                    zip.write_all(contents.as_bytes()).unwrap();
                }
                zip.finish().unwrap();
                std::fs::write(source.join("homeboy.json"), serde_json::json!({
                    "id": id, "remote_path": live(id), "build_artifact": "plugin.zip",
                    "extensions": {"batch-fixture": {}},
                    "version_targets": [{"file":format!("{id}.php"), "pattern":"Version: ([0-9.]+)"}]
                }).to_string()).unwrap();
                paths.push((id, source));
            }
            let project = project_with_component_dirs(
                &paths
                    .iter()
                    .map(|(id, path)| (*id, path.as_path()))
                    .collect::<Vec<_>>(),
            );
            let base = root.to_str().unwrap();
            let bin = root.join("bin");
            std::fs::create_dir(&bin).unwrap();
            homeboy_test_support::write_executable(
                bin.join("mv"),
                format!("#!/bin/sh\n/bin/mv \"$@\" || exit $?\nif [ \"$1\" = -fT ]; then printf 'switch %s\\n' \"${{3##*/}}\" >> {}; fi\n", trace.display()),
                0o755,
            ).unwrap();
            let mut client = crate::test_support::local_client();
            client
                .env
                .insert("PATH".into(), format!("{}:$PATH", bin.display()));
            let ctx = RemoteProjectContext {
                project: project.clone(),
                server_id: "test-server".into(),
                server: serde_json::from_value(
                    serde_json::json!({"id":"test-server","host":"localhost","user":"test"}),
                )
                .unwrap(),
                client,
                base_path: Some(base.into()),
            };
            let config = DeployConfig {
                all: true,
                skip_build: true,
                no_pull: true,
                force: true,
                ..Default::default()
            };
            let data_root = homeboy_core::paths::homeboy_data().unwrap();
            let run = || {
                let mut artifacts = crate::preparation::DeploymentArtifactStore::default();
                let PreparedDeployment::Apply(mut plan) = prepare_components(
                    &data_root,
                    &config,
                    &project,
                    &ctx,
                    base,
                    &mut artifacts,
                    None,
                )
                .unwrap() else {
                    panic!("expected apply plan");
                };
                // Explicitly put the older consumer first in the incoming plan.
                plan.prepared_deployments
                    .deployments
                    .sort_by_key(|p| p.local_version.clone());
                assert_eq!(plan.prepared_deployments[0].component.id, "consumer");
                apply_prepared_components(&data_root, *plan, &ctx, base, None).unwrap()
            };
            std::fs::write(&fail_stage, "").unwrap();
            let failed = run();
            assert_eq!(failed.summary.failed, 2, "{:?}", failed.results);
            for id in ["provider", "consumer"] {
                assert_eq!(
                    std::fs::read_to_string(live(id).join("version")).unwrap(),
                    "old"
                );
            }
            assert_eq!(
                std::fs::read_to_string(&trace).unwrap(),
                "stage provider\nstage consumer\n"
            );
            std::fs::remove_file(&trace).unwrap();
            std::fs::remove_file(&fail_stage).unwrap();

            let success = run();
            assert_eq!(success.summary.succeeded, 2, "{:?}", success.results);
            assert_eq!(
                success
                    .results
                    .iter()
                    .map(|row| row.id.as_str())
                    .collect::<Vec<_>>(),
                ["provider", "consumer"]
            );
            assert_eq!(
                std::fs::read_to_string(&trace).unwrap(),
                "stage provider\nstage consumer\nswitch provider\nswitch consumer\nrefresh provider\nrefresh consumer\n"
            );
        });
    }

    /// homeboy#14973: a project-scoped `post:deploy:project` hook must run
    /// exactly once per deploy invocation, after the last component — not
    /// once per component the way `post:deploy` does. Two real components
    /// deploy here; the hook appends one line to a counter file, so a
    /// per-component regression (two lines) is caught the same way a
    /// zero-lines regression (never wired up) would be.
    #[test]
    fn project_scoped_post_deploy_hook_runs_once_across_a_multi_component_deploy() {
        with_isolated_home(|home| {
            let alpha_dir = TempDir::new().expect("alpha component dir");
            let beta_dir = TempDir::new().expect("beta component dir");
            for (dir, id) in [(&alpha_dir, "alpha"), (&beta_dir, "beta")] {
                let manifest = serde_json::json!({
                    "id": id,
                    "remote_path": format!("plugins/{id}"),
                    "build_artifact": "dist",
                });
                std::fs::write(dir.path().join("homeboy.json"), manifest.to_string())
                    .expect("write component manifest");
                let artifact_dir = dir.path().join("dist");
                std::fs::create_dir_all(&artifact_dir).expect("artifact dir");
                std::fs::write(artifact_dir.join(format!("{id}.php")), "<?php\n// v1\n")
                    .expect("artifact payload");
            }

            let counter_path = home.path().join("post-deploy-project-hook-runs.txt");
            let project = Project {
                hooks: HashMap::from([(
                    homeboy_extension_contract::HookEvent::PostDeployProject,
                    vec![format!("echo run >> {}", counter_path.display())],
                )]),
                ..project_with_component_dirs(&[
                    ("alpha", alpha_dir.path()),
                    ("beta", beta_dir.path()),
                ])
            };

            let install_root = TempDir::new().expect("install root");
            // rsync creates the final path segment but not missing
            // intermediate parents, so pre-create the shared "plugins"
            // parent both components deploy under.
            std::fs::create_dir_all(install_root.path().join("plugins"))
                .expect("pre-create plugins parent dir");
            let base_path = install_root.path().to_string_lossy().to_string();

            let ctx = RemoteProjectContext {
                project: project.clone(),
                server_id: "test-server".to_string(),
                server: homeboy_core::server::Server {
                    id: "test-server".to_string(),
                    aliases: Vec::new(),
                    host: "localhost".to_string(),
                    user: "test".to_string(),
                    port: 22,
                    identity_file: None,
                    kind: None,
                    auth: None,
                    env: HashMap::new(),
                    runner: None,
                },
                client: crate::test_support::local_client(),
                base_path: Some(base_path.clone()),
            };

            let config = DeployConfig {
                all: true,
                skip_build: true,
                no_pull: true,
                force: true,
                ..Default::default()
            };

            let data_root = homeboy_core::paths::homeboy_data().expect("data root");
            let mut artifacts = crate::preparation::DeploymentArtifactStore::default();

            let deployment = prepare_components(
                &data_root,
                &config,
                &project,
                &ctx,
                &base_path,
                &mut artifacts,
                None,
            )
            .expect("both components must resolve and plan");

            let plan = match deployment {
                PreparedDeployment::Apply(plan) => plan,
                PreparedDeployment::Complete(result) => panic!(
                    "expected an Apply plan for two real components, got a short-circuited \
                     Complete result: {:?}",
                    result.summary
                ),
            };

            let result = apply_prepared_components(&data_root, *plan, &ctx, &base_path, None)
                .expect("apply must succeed for both components");

            assert_eq!(
                result.summary.succeeded, 2,
                "both components must actually deploy: {:?}",
                result.results
            );

            let counter_contents = std::fs::read_to_string(&counter_path).unwrap_or_default();
            let run_count = counter_contents.lines().filter(|l| *l == "run").count();
            assert_eq!(
                run_count, 1,
                "post:deploy:project must run exactly once for a 2-component deploy, not once \
                 per component (contents: {:?})",
                counter_contents
            );
        });
    }

    #[test]
    fn check_uncommitted_changes_passes_for_clean_git_repo() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path();

        // Initialize an empty git repo with one commit so the working dir is clean.
        let run = |args: &[&str]| homeboy_test_support::git::run(path, args);
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        run(&["commit", "--allow-empty", "-q", "-m", "init"]);

        let component = make_component("test", &path.to_string_lossy());
        check_uncommitted_changes(&[component]).expect("clean git repo should pass");
    }

    #[test]
    fn check_uncommitted_changes_ignores_homeboy_build_artifacts() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path();

        init_clean_repo(path);
        std::fs::create_dir_all(path.join(".homeboy-build")).expect("build dir");
        std::fs::write(path.join(".homeboy-build/plugin.zip"), "artifact").expect("artifact");

        let component = make_component("test", &path.to_string_lossy());
        check_uncommitted_changes(&[component])
            .expect("generated Homeboy deploy artifacts should not block deploy");
    }

    #[test]
    fn check_uncommitted_changes_ignores_untracked_deploy_target_debris() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path();

        init_clean_repo(path);
        std::fs::create_dir_all(path.join("wp-content/plugins/sample-plugin/sample-plugin"))
            .expect("deploy debris dir");
        std::fs::write(
            path.join("wp-content/plugins/sample-plugin/sample-plugin/plugin.php"),
            "<?php",
        )
        .expect("deploy debris file");

        let mut component = make_component("sample-plugin", &path.to_string_lossy());
        component.remote_path = "wp-content/plugins/sample-plugin".to_string();
        component.build_artifact = Some("dist/sample-plugin.zip".to_string());

        check_uncommitted_changes(&[component])
            .expect("untracked deploy-target debris should not block deploy");
    }

    #[test]
    fn check_uncommitted_changes_still_rejects_source_changes() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path();

        let run = |args: &[&str]| homeboy_test_support::git::run(path, args);
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        run(&["commit", "--allow-empty", "-q", "-m", "init"]);
        std::fs::create_dir_all(path.join(".homeboy-build")).expect("build dir");
        std::fs::write(path.join(".homeboy-build/plugin.zip"), "artifact").expect("artifact");
        std::fs::write(path.join("src.rs"), "source\n").expect("source");

        let component = make_component("test", &path.to_string_lossy());
        let err = check_uncommitted_changes(&[component])
            .expect_err("source changes should still block deploy");

        assert!(err.message.contains("uncommitted changes"));
        assert!(err.message.contains("src.rs"));
        assert!(err.message.contains("known generated artifacts ignored"));
        assert!(err.message.contains(".homeboy-build/"));
    }

    #[test]
    fn auto_pull_version_drift_message_reports_changed_version() {
        let component = make_component("sample-plugin", "/tmp/sample-plugin");

        let message =
            auto_pull_version_drift_message(&component, Some("0.139.12"), Some("0.139.13"))
                .expect("version drift message");

        assert!(message.contains("sample-plugin"));
        assert!(message.contains("0.139.12"));
        assert!(message.contains("0.139.13"));
    }

    #[test]
    fn auto_pull_version_drift_message_skips_unchanged_version() {
        let component = make_component("sample-plugin", "/tmp/sample-plugin");

        assert!(
            auto_pull_version_drift_message(&component, Some("0.139.12"), Some("0.139.12"))
                .is_none()
        );
    }

    #[test]
    fn tagged_deploy_allows_head_ahead_of_latest_tag() {
        let dir = TempDir::new().expect("temp dir");
        init_repo_with_tag_gap(dir.path());

        let component = make_component("test", &dir.path().to_string_lossy());
        let mut config = base_deploy_config();
        config.tagged = true;

        check_unreleased_commits(&[component], &config)
            .expect("--tagged deploys the latest tag and should not require --force");
    }

    #[test]
    fn default_tagged_release_guard_still_blocks_unreleased_head() {
        with_release_provider();
        let dir = TempDir::new().expect("temp dir");
        init_repo_with_tag_gap(dir.path());

        let component = make_component("test", &dir.path().to_string_lossy());
        let config = base_deploy_config();

        let err = check_unreleased_commits(&[component], &config)
            .expect_err("default tag deploy should still require an explicit override");
        assert!(
            err.message.contains("HEAD has unreleased commits"),
            "unexpected error: {}",
            err.message
        );
    }

    #[test]
    fn default_release_guard_accepts_component_prefixed_tag_at_head() {
        with_release_provider();
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        let plugin_path = root.join("plugins/host/studio-native");
        let theme_path = root.join("themes/host/studio-native");

        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test"]);
        std::fs::create_dir_all(&plugin_path).expect("plugin path");
        std::fs::create_dir_all(&theme_path).expect("theme path");
        std::fs::write(plugin_path.join("package.json"), r#"{"version":"0.13.3"}"#)
            .expect("plugin file");
        std::fs::write(theme_path.join("style.css"), "Version: 0.1.3\n").expect("theme file");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "release components"]);
        run_git(root, &["tag", "studio-native-v0.13.3"]);
        run_git(root, &["tag", "studio-native-theme-v0.1.3"]);
        run_git(root, &["tag", "v0.13.2"]);

        let components = vec![
            make_component("studio-native", &plugin_path.to_string_lossy()),
            make_component("studio-native-theme", &theme_path.to_string_lossy()),
        ];

        check_unreleased_commits(&components, &base_deploy_config())
            .expect("freshly released nested components must pass the default deploy gate");
    }

    #[test]
    fn default_release_guard_rejects_commits_after_component_prefixed_tag() {
        with_release_provider();
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path();
        let plugin_path = root.join("plugins/host/studio-native");

        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test"]);
        std::fs::create_dir_all(&plugin_path).expect("plugin path");
        std::fs::write(plugin_path.join("package.json"), r#"{"version":"0.13.3"}"#)
            .expect("plugin file");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "release studio native"]);
        run_git(root, &["tag", "studio-native-v0.13.3"]);
        run_git(root, &["tag", "v0.13.2"]);

        std::fs::write(plugin_path.join("package.json"), r#"{"version":"0.13.4"}"#)
            .expect("plugin file update");
        run_git(root, &["add", "."]);
        run_git(
            root,
            &["commit", "-q", "-m", "fix: unreleased plugin change"],
        );

        let component = make_component("studio-native", &plugin_path.to_string_lossy());
        let err = check_unreleased_commits(&[component], &base_deploy_config())
            .expect_err("component commits after the prefixed release tag must still be refused");

        assert!(
            err.message
                .contains("studio-native (1 commits ahead of studio-native-v0.13.3)"),
            "unexpected error: {}",
            err.message
        );
        assert!(
            !err.message.contains("v0.13.2"),
            "deploy gate must not fall back to the stale plain tag: {}",
            err.message
        );
    }

    #[test]
    fn outdated_dry_run_reports_build_then_cache_timing() {
        // The exact-ref checkout and cache must not see another test's Homeboy roots.
        const CHILD: &str = "HOMEBOY_DEPLOY_TIMING_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            use homeboy_core::test_support::{HermeticTestContext, TestBinary};
            let output = HermeticTestContext::new()
                .command(TestBinary::CurrentTest)
                .args([
                    "--exact",
                    "orchestration::tests::outdated_dry_run_reports_build_then_cache_timing",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .expect("run isolated dry-run fixture");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        with_isolated_home(|_| {
            let extension = homeboy_core::paths::extension("timing-fixture").unwrap();
            std::fs::create_dir_all(&extension).unwrap();
            std::fs::write(
                extension.join("timing-fixture.json"),
                r#"{
                "name":"Timing fixture", "version":"1.0.0",
                "build":{"cache":{"recipe":"timing-fixture"}}
            }"#,
            )
            .unwrap();
            std::fs::write(
                extension.join(".source-requested-ref"),
                format!("v{}", homeboy_product_identity::product_version()),
            )
            .unwrap();

            let source = TempDir::new().unwrap();
            let target = TempDir::new().unwrap();
            let root = source.path();
            std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
            std::fs::write(root.join("version.txt"), "1.0.0\n").unwrap();
            std::fs::write(root.join("homeboy.json"), serde_json::json!({
                "id": "fixture",
                "remote_path": "plugins/fixture",
                "build_artifact": "build/fixture.bin",
                "extensions": {"timing-fixture": {}},
                "version_targets": [{"file": "version.txt", "pattern": "(1\\.0\\.0)"}],
                "scripts": {"build": ["sleep 0.1 && mkdir -p build && echo payload > build/fixture.bin"]}
            }).to_string()).unwrap();
            run_git(root, &["init", "-q"]);
            run_git(root, &["config", "user.email", "test@example.com"]);
            run_git(root, &["config", "user.name", "Test"]);
            run_git(root, &["add", "."]);
            run_git(root, &["commit", "-qm", "fixture"]);
            run_git(root, &["branch", "build-source"]);
            // Both runs use a fresh detached tree, so the second can only
            // obtain the package from the content-keyed cache.
            run_git(root, &["commit", "--allow-empty", "-qm", "advance HEAD"]);
            let project = project_with_component_dirs(&[("fixture", root)]);
            let base_path = target.path().to_string_lossy();
            let ctx = RemoteProjectContext {
                project: project.clone(),
                server_id: "fixture".into(),
                server: homeboy_core::server::Server {
                    id: "fixture".into(),
                    aliases: Vec::new(),
                    host: "localhost".into(),
                    user: "test".into(),
                    port: 22,
                    identity_file: None,
                    kind: None,
                    auth: None,
                    env: HashMap::new(),
                    runner: None,
                },
                client: crate::test_support::local_client(),
                base_path: Some(base_path.to_string()),
            };
            let config = DeployConfig {
                outdated: true,
                dry_run: true,
                requested_ref: Some("build-source".into()),
                skip_deps_hydration: true,
                no_pull: true,
                ..Default::default()
            };
            let data_root = homeboy_core::paths::homeboy_data().unwrap();
            for expected in ["build.built", "build.cache"] {
                let deployment = prepare_components(
                    &data_root,
                    &config,
                    &project,
                    &ctx,
                    &base_path,
                    &mut crate::preparation::DeploymentArtifactStore::default(),
                    None,
                )
                .expect("prepare dry run");
                let PreparedDeployment::Complete(result) = deployment else {
                    panic!("dry run must not apply");
                };
                assert_eq!(result.results.len(), 1, "{:?}", result.results);
                let report = result.results[0]
                    .phase_timings
                    .as_ref()
                    .unwrap_or_else(|| panic!("missing timings: {:?}", result.results[0]));
                let build_spans: Vec<_> = report
                    .spans
                    .iter()
                    .filter(|span| span.id.starts_with("build."))
                    .collect();
                assert_eq!(build_spans.len(), 1, "{report:?}");
                assert_eq!(build_spans[0].id, expected);
                let duration = build_spans[0].duration_ms.unwrap();
                assert!(duration > 0.0);
                if expected == "build.built" {
                    assert!(duration >= 100.0, "fresh build took {duration} ms");
                }
            }
            assert!(!target.path().join("plugins/fixture").exists());
        });
    }

    #[test]
    fn default_dry_run_plans_latest_tag_not_feature_branch_head() {
        let dir = TempDir::new().expect("temp dir");
        init_repo_with_tag_gap(dir.path());
        run_git(dir.path(), &["checkout", "-q", "-b", "feature/deploy"]);

        let component = make_component("demo", &dir.path().to_string_lossy());
        let mut config = base_deploy_config();
        config.dry_run = true;

        let result = run_dry_run_mode(
            &[component],
            &HashMap::new(),
            &HashMap::new(),
            &Project::default(),
            "",
            &config,
            &HashMap::new(),
        )
        .expect("default dry-run should plan the latest deploy tag");

        let planned_ref = result.results[0]
            .deployed_ref
            .as_deref()
            .expect("planned deploy ref");
        assert!(
            planned_ref.starts_with("v1.0.0"),
            "default dry-run should plan the latest tag, got {planned_ref}"
        );
        assert!(
            !planned_ref.contains("feature/deploy"),
            "default dry-run must not plan the current feature branch HEAD: {planned_ref}"
        );
    }

    #[test]
    fn head_dry_run_explicitly_plans_current_branch_head() {
        let dir = TempDir::new().expect("temp dir");
        init_repo_with_tag_gap(dir.path());
        homeboy_test_support::git::run(dir.path(), &["checkout", "-q", "-b", "feature/deploy"]);

        let component = make_component("demo", &dir.path().to_string_lossy());
        let mut config = base_deploy_config();
        config.dry_run = true;
        config.head = true;

        let result = run_dry_run_mode(
            &[component],
            &HashMap::new(),
            &HashMap::new(),
            &Project::default(),
            "",
            &config,
            &HashMap::new(),
        )
        .expect("--head dry-run should plan the current branch");

        assert_eq!(
            result.results[0].deployed_ref.as_deref(),
            Some("feature/deploy (HEAD)")
        );
    }

    #[test]
    fn release_set_dry_run_accepts_unchanged_managed_worktree_attachment() {
        let source = TempDir::new().expect("source repo");
        init_repo_with_tag_gap(source.path());
        let worktree_root = TempDir::new().expect("worktree root");
        let attachment = worktree_root.path().join("fixture");
        run_git(
            source.path(),
            &[
                "worktree",
                "add",
                "--detach",
                attachment.to_str().expect("attachment path"),
                "v1.0.0",
            ],
        );

        let mut preflighted = artifact_component(
            "fixture",
            attachment.to_str().expect("attachment path"),
            "dist/fixture.zip",
        );
        let mut preflight_settings = HashMap::new();
        preflight_settings.insert("first".to_string(), serde_json::json!(1));
        preflight_settings.insert("second".to_string(), serde_json::json!(2));
        preflighted.extensions = Some(HashMap::from([(
            "fixture-packager".to_string(),
            homeboy_core::component::ScopedExtensionConfig {
                settings: preflight_settings,
                ..Default::default()
            },
        )]));

        // Loading the attachment again reconstructs map-backed config with a
        // different insertion order while preserving the effective component.
        let mut loaded = preflighted.clone();
        let mut loaded_settings = HashMap::new();
        loaded_settings.insert("second".to_string(), serde_json::json!(2));
        loaded_settings.insert("first".to_string(), serde_json::json!(1));
        loaded.extensions = Some(HashMap::from([(
            "fixture-packager".to_string(),
            homeboy_core::component::ScopedExtensionConfig {
                settings: loaded_settings,
                ..Default::default()
            },
        )]));

        let mut config = base_deploy_config();
        config.dry_run = true;
        config.requested_refs =
            std::collections::BTreeMap::from([("fixture".to_string(), "v1.0.0".to_string())]);
        config.resolved_refs = std::collections::BTreeMap::from([(
            "fixture".to_string(),
            homeboy_test_support::git::output(source.path(), &["rev-parse", "v1.0.0"]),
        )]);
        config.preflighted_source_paths = std::collections::BTreeMap::from([(
            "fixture".to_string(),
            preflighted.local_path.clone(),
        )]);
        config.preflighted_component_identities = std::collections::BTreeMap::from([(
            "fixture".to_string(),
            preflighted
                .canonical_attachment_identity()
                .expect("preflight identity"),
        )]);

        validate_preflighted_component_identities(&[loaded.clone()], &config)
            .expect("unchanged attachment must pass the release-set guard");
        let result = run_dry_run_mode(
            &[loaded],
            &HashMap::new(),
            &HashMap::new(),
            &Project::default(),
            "",
            &config,
            &HashMap::new(),
        )
        .expect("unchanged attachment must reach exact-ref dry-run planning");

        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].status, "planned");
    }

    #[test]
    fn release_set_attachment_drift_fails_before_dry_run_materialization() {
        let component = artifact_component("fixture", "/source/fixture", "dist/fixture.zip");
        let mut config = base_deploy_config();
        config.dry_run = true;
        config.preflighted_source_paths = std::collections::BTreeMap::from([(
            "fixture".to_string(),
            component.local_path.clone(),
        )]);
        config.preflighted_component_identities = std::collections::BTreeMap::from([(
            "fixture".to_string(),
            component
                .canonical_attachment_identity()
                .expect("preflight identity"),
        )]);

        let mut changed_path = component.clone();
        changed_path.local_path = "/source/other-fixture".to_string();
        let err = validate_preflighted_component_identities(&[changed_path], &config)
            .expect_err("path drift must fail before dry-run planning");
        assert!(err.message.contains("changed after release-set preflight"));

        let mut changed_config = component;
        changed_config.remote_path = "wp-content/plugins/changed".to_string();
        let err = validate_preflighted_component_identities(&[changed_config], &config)
            .expect_err("config drift must fail before dry-run planning");
        assert!(err.message.contains("changed after release-set preflight"));
    }

    #[test]
    fn release_set_preflight_ignores_execution_resolved_build_artifact() {
        // Regression for #9205: deploy planning resolves `build_artifact` to an
        // absolute path (`resolve_path_string`) after preflight captured the
        // pre-resolution component, so the raw serialization reported a clean
        // attachment as "changed after release-set preflight". The drift guard
        // must ignore this deterministic, execution-only derivation.
        let component = artifact_component("agents-api", "/source/agents-api", "dist/plugin.zip");
        let mut config = base_deploy_config();
        config.dry_run = true;
        config.preflighted_source_paths = std::collections::BTreeMap::from([(
            "agents-api".to_string(),
            component.local_path.clone(),
        )]);
        // Preflight captured the component BEFORE build_artifact resolution.
        config.preflighted_component_identities = std::collections::BTreeMap::from([(
            "agents-api".to_string(),
            component
                .canonical_attachment_identity()
                .expect("preflight identity"),
        )]);

        // Execution loads the same attachment, then resolves build_artifact to an
        // absolute path — the only field deploy planning mutates post-resolution.
        let mut executed = component.clone();
        executed.build_artifact = Some("/source/agents-api/dist/plugin.zip".to_string());

        validate_preflighted_component_identities(&[executed], &config).expect(
            "a build_artifact resolved only during execution must not count as attachment drift",
        );
    }

    #[test]
    fn release_set_preflight_still_fails_on_real_config_drift_despite_ignoring_build_artifact() {
        // The build_artifact exclusion must not weaken the guard: a genuine
        // config change (a different *configured* artifact) still drifts because
        // it changes other fields, and any non-derived field change is caught.
        let component = artifact_component("agents-api", "/source/agents-api", "dist/plugin.zip");
        let mut config = base_deploy_config();
        config.dry_run = true;
        config.preflighted_source_paths = std::collections::BTreeMap::from([(
            "agents-api".to_string(),
            component.local_path.clone(),
        )]);
        config.preflighted_component_identities = std::collections::BTreeMap::from([(
            "agents-api".to_string(),
            component
                .canonical_attachment_identity()
                .expect("preflight identity"),
        )]);

        let mut drifted = component;
        drifted.extract_command = Some("tar xzf {artifact}".to_string());
        let err = validate_preflighted_component_identities(&[drifted], &config)
            .expect_err("real config drift must still fail closed");
        assert!(err.message.contains("changed after release-set preflight"));
    }

    /// Build a monorepo whose components each get their own bump commit and tag,
    /// mirroring a real `homeboy release` run over a multi-component project.
    ///
    /// Layout matches the #9963 report: a theme plus two plugins, each with a
    /// prior release tag and a newly created one.
    fn init_monorepo_with_per_component_tags(path: &Path) {
        run_git(path, &["init", "-q"]);
        run_git(path, &["config", "user.email", "test@example.com"]);
        run_git(path, &["config", "user.name", "Test"]);

        for (dir, file, version) in [
            ("theme", "style.css", "0.2.1"),
            ("plugins/forms", "forms.php", "0.2.0"),
            ("plugins/core", "core.php", "0.1.0"),
        ] {
            std::fs::create_dir_all(path.join(dir)).expect("component dir");
            std::fs::write(path.join(dir).join(file), format!("Version: {version}\n"))
                .expect("write version file");
        }
        run_git(path, &["add", "-A"]);
        run_git(path, &["commit", "-qm", "initial"]);
        // Prior release tags all point at the base commit.
        run_git(path, &["tag", "theme-v0.2.1"]);
        run_git(path, &["tag", "forms-v0.2.0"]);
        run_git(path, &["tag", "core-v0.1.0"]);

        // The new release: one bump commit + tag per component.
        for (dir, file, version, tag) in [
            ("theme", "style.css", "0.2.2", "theme-v0.2.2"),
            ("plugins/forms", "forms.php", "0.2.1", "forms-v0.2.1"),
            ("plugins/core", "core.php", "0.1.1", "core-v0.1.1"),
        ] {
            std::fs::write(path.join(dir).join(file), format!("Version: {version}\n"))
                .expect("write bumped version");
            run_git(path, &["commit", "-qam", &format!("bump {dir}")]);
            run_git(path, &["tag", tag]);
        }
    }

    fn monorepo_component(id: &str, root: &Path, relative: &str, version_file: &str) -> Component {
        let mut component = make_component(id, &root.join(relative).to_string_lossy());
        component.version_targets = Some(vec![homeboy_core::component::VersionTarget {
            file: version_file.to_string(),
            pattern: Some("Version:\\s*([0-9.]+)".to_string()),
            artifact_path: None,
        }]);
        component
    }

    /// Regression for #9963: resolving tags lazily inside the checkout loop let
    /// an earlier component's detached checkout rewind HEAD, so later components
    /// resolved their *previous* release tag via `git tag --merged HEAD`.
    #[test]
    fn deploy_tags_resolve_against_pristine_head_for_every_component() {
        let dir = TempDir::new().expect("temp dir");
        init_monorepo_with_per_component_tags(dir.path());

        let components = vec![
            monorepo_component("theme", dir.path(), "theme", "style.css"),
            monorepo_component("forms", dir.path(), "plugins/forms", "forms.php"),
            monorepo_component("core", dir.path(), "plugins/core", "core.php"),
        ];

        let resolved = resolve_deploy_tags(&components, None).expect("resolve deploy tags");

        let tags: Vec<&str> = resolved.iter().map(|entry| entry.tag.as_str()).collect();
        assert_eq!(
            tags,
            vec!["theme-v0.2.2", "forms-v0.2.1", "core-v0.1.1"],
            "every component must resolve the tag it was just released with, \
             not the previous release it would see after a sibling checkout rewound HEAD"
        );
    }

    /// Regression for #9963: components sharing one git root but deploying
    /// different commits cannot be checked out in place — the last checkout would
    /// supply the packaged content for all of them.
    #[test]
    fn shared_git_root_with_differing_commits_is_routed_to_isolated_materialization() {
        let dir = TempDir::new().expect("temp dir");
        init_monorepo_with_per_component_tags(dir.path());

        let components = vec![
            monorepo_component("theme", dir.path(), "theme", "style.css"),
            monorepo_component("forms", dir.path(), "plugins/forms", "forms.php"),
            monorepo_component("core", dir.path(), "plugins/core", "core.php"),
        ];

        let resolved = resolve_deploy_tags(&components, None).expect("resolve deploy tags");
        let (in_place, shared_root) = partition_shared_root_conflicts(resolved);

        assert!(
            in_place.is_empty(),
            "no component may be checked out in place when siblings need different commits"
        );
        let mut ids: Vec<&str> = shared_root
            .iter()
            .map(|entry| entry.component.id.as_str())
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["core", "forms", "theme"]);
    }

    /// A single-root component (the common non-monorepo case) must keep using the
    /// cheap in-place checkout rather than paying for an isolated worktree.
    #[test]
    fn unshared_git_roots_still_check_out_in_place() {
        let first = TempDir::new().expect("first temp dir");
        let second = TempDir::new().expect("second temp dir");
        init_repo_with_tag_gap(first.path());
        init_repo_with_tag_gap(second.path());

        let components = vec![
            make_component("first", &first.path().to_string_lossy()),
            make_component("second", &second.path().to_string_lossy()),
        ];

        let resolved = resolve_deploy_tags(&components, None).expect("resolve deploy tags");
        let (in_place, shared_root) = partition_shared_root_conflicts(resolved);

        assert_eq!(
            in_place.len(),
            2,
            "separate repos never contend for a worktree"
        );
        assert!(shared_root.is_empty());
    }

    /// Components sharing a root that all resolve to the *same* commit are not in
    /// conflict — one checkout serves them all.
    #[test]
    fn shared_git_root_at_one_commit_checks_out_in_place() {
        let dir = TempDir::new().expect("temp dir");
        init_monorepo_with_per_component_tags(dir.path());

        // Both components resolve to the same tag commit, so a single in-place
        // checkout is sufficient and correct.
        let components = vec![
            monorepo_component("theme", dir.path(), "theme", "style.css"),
            monorepo_component("theme-dup", dir.path(), "theme", "style.css"),
        ];

        let resolved = resolve_deploy_tags(&components, Some("0.2.2")).expect("resolve tags");
        let (in_place, shared_root) = partition_shared_root_conflicts(resolved);

        assert_eq!(in_place.len(), 2, "one commit needs only one checkout");
        assert!(shared_root.is_empty());
    }

    #[test]
    fn checkout_deploy_tags_restores_prior_checkout_when_later_checkout_fails() {
        let first = TempDir::new().expect("first temp dir");
        let second = TempDir::new().expect("second temp dir");
        init_repo_with_tag_gap(first.path());
        init_clean_repo(second.path());

        let starting_ref =
            homeboy_test_support::git::output(first.path(), &["symbolic-ref", "--short", "HEAD"]);
        let starting_head = homeboy_test_support::git::output(first.path(), &["rev-parse", "HEAD"]);
        let components = vec![
            make_component("first", &first.path().to_string_lossy()),
            make_component("second", &second.path().to_string_lossy()),
        ];

        let err = match checkout_deploy_tags(&components, Some("1.0.0")) {
            Ok(_) => panic!("missing later tag should fail checkout_deploy_tags"),
            Err(err) => err,
        };

        assert!(
            err.message
                .contains("Failed to checkout tag v1.0.0 for 'second'"),
            "unexpected error: {}",
            err.message
        );
        assert_eq!(
            homeboy_test_support::git::output(first.path(), &["symbolic-ref", "--short", "HEAD"]),
            starting_ref,
            "first component should be restored to its starting branch"
        );
        assert_eq!(
            homeboy_test_support::git::output(first.path(), &["rev-parse", "HEAD"]),
            starting_head,
            "first component should be restored to its starting commit"
        );
    }

    #[test]
    fn provenance_ref_reports_tag_and_sha_without_gap() {
        let checkout = TagCheckout {
            component_id: "demo".to_string(),
            tag: "v1.0.0".to_string(),
            original_ref: "main".to_string(),
            local_path: "/tmp/demo".to_string(),
            tag_sha: Some("abc1234".to_string()),
            head_ahead: 0,
        };

        assert_eq!(checkout.provenance_ref(), "v1.0.0 (abc1234)");
    }

    #[test]
    fn provenance_ref_flags_stale_tag_when_head_was_ahead() {
        let checkout = TagCheckout {
            component_id: "demo".to_string(),
            tag: "v1.0.0".to_string(),
            original_ref: "release/main".to_string(),
            local_path: "/tmp/demo".to_string(),
            tag_sha: Some("abc1234".to_string()),
            head_ahead: 2,
        };

        let label = checkout.provenance_ref();
        assert!(
            label.starts_with("v1.0.0 (abc1234)"),
            "stale ref must still name the exact tag and sha: {label}"
        );
        assert!(
            label.contains("HEAD was 2 commit(s) ahead, not deployed"),
            "stale ref must disclose the undeployed HEAD commits: {label}"
        );
    }

    #[test]
    fn checkout_deploy_tags_records_head_ahead_for_stale_tag() {
        let dir = TempDir::new().expect("temp dir");
        init_repo_with_tag_gap(dir.path());

        let component = make_component("demo", &dir.path().to_string_lossy());
        let checkouts =
            checkout_deploy_tags(&[component], None).expect("stale-tag checkout should succeed");

        assert_eq!(checkouts.len(), 1, "one component should be checked out");
        let checkout = &checkouts[0];
        assert_eq!(checkout.tag, "v1.0.0");
        assert_eq!(
            checkout.head_ahead, 1,
            "HEAD was one commit ahead of the deployed tag"
        );
        assert!(
            checkout.tag_sha.is_some(),
            "deployed tag sha should be resolved for provenance"
        );
        assert!(
            checkout
                .provenance_ref()
                .contains("HEAD was 1 commit(s) ahead, not deployed"),
            "provenance must disclose the stale-tag gap: {}",
            checkout.provenance_ref()
        );

        // checkout_deploy_tags leaves the repo on the tag; restore for cleanliness.
        restore_branches(&checkouts);
    }

    #[test]
    fn expected_version_rejects_stale_component_worktree() {
        let dir = TempDir::new().expect("temp dir");
        let package_json = dir.path().join("package.json");
        std::fs::write(&package_json, r#"{"version":"1.0.0"}"#).expect("write package.json");

        let mut component = make_component("demo", &dir.path().to_string_lossy());
        component.version_targets = Some(vec![homeboy_core::component::VersionTarget {
            file: "package.json".to_string(),
            pattern: Some(r#""version"\s*:\s*"([^"]+)""#.to_string()),
            artifact_path: None,
        }]);

        let err = verify_expected_version(&[component], "1.0.1")
            .expect_err("stale registered worktree must not pass release deploy preflight");

        assert!(
            err.message
                .contains("local version is 1.0.0 (expected 1.0.1)"),
            "unexpected error: {}",
            err.message
        );
    }

    #[test]
    fn deploy_preflight_aborts_batch_when_later_artifact_is_missing() {
        let dir = TempDir::new().expect("temp dir");
        let ready_path = dir.path().join("ready");
        let missing_path = dir.path().join("missing");
        std::fs::create_dir_all(ready_path.join("dist")).expect("ready dist");
        std::fs::create_dir_all(&missing_path).expect("missing component dir");
        let file =
            std::fs::File::create(ready_path.join("dist/ready.zip")).expect("ready artifact");
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("ready.php", zip::write::FileOptions::default())
            .expect("zip entry");
        use std::io::Write as _;
        zip.write_all(b"ready").expect("zip contents");
        zip.finish().expect("finish zip");

        let components = vec![
            artifact_component("ready", &ready_path.to_string_lossy(), "dist/ready.zip"),
            artifact_component(
                "missing",
                &missing_path.to_string_lossy(),
                "dist/missing.zip",
            ),
        ];
        let project = Project {
            id: "site".to_string(),
            ..Project::default()
        };
        let mut config = base_deploy_config();
        config.skip_build = true;
        config.force = true;

        let failures = match prepare_component_deployments(
            &components,
            &config,
            &project,
            "/srv/site",
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        ) {
            Ok(_) => panic!("a later missing artifact must abort the whole deploy batch"),
            Err(failures) => failures,
        };

        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].id, "missing");
        assert_eq!(failures[0].status, "failed");
        assert!(
            failures[0]
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("missing.zip"),
            "unexpected error: {:?}",
            failures[0].error
        );
    }

    #[test]
    fn exact_ref_preflight_packages_verified_subpath_not_stale_checkout_artifact() {
        with_isolated_home(|_| exact_ref_preflight_fixture(None));
    }

    #[test]
    fn exact_ref_command_preparation_rebuilds_extension_owned_artifact() {
        with_isolated_home(|home| {
            let extension_dir = home
                .path()
                .join(".config/homeboy/extensions/fixture-packager");
            std::fs::create_dir_all(&extension_dir).expect("extension directory");
            std::fs::write(
                extension_dir.join("fixture-packager.json"),
                r#"{"name":"fixture-packager","version":"1.0.0","build":{"extension_script":"build.sh","artifact_pattern":"build/plugin.zip"}}"#,
            )
            .expect("extension manifest");
            std::fs::write(
                extension_dir.join("build.sh"),
                "mkdir -p build\n[ -f build/plugin.zip ] || git archive --format=zip --output=build/plugin.zip HEAD\n",
            )
            .expect("extension build script");

            let repo = TempDir::new().expect("repo");
            run_git(repo.path(), &["init", "-q"]);
            run_git(repo.path(), &["config", "user.email", "test@example.com"]);
            run_git(repo.path(), &["config", "user.name", "Test"]);
            std::fs::write(repo.path().join("payload.txt"), "stale\n").expect("stale payload");
            std::fs::create_dir_all(repo.path().join("build")).expect("build directory");
            std::fs::write(repo.path().join("build/plugin.zip"), "stale artifact\n")
                .expect("stale artifact");
            run_git(repo.path(), &["add", "."]);
            run_git(repo.path(), &["commit", "-q", "-m", "stale artifact"]);

            std::fs::write(repo.path().join("payload.txt"), "requested\n")
                .expect("requested payload");
            run_git(repo.path(), &["commit", "-am", "requested", "-q"]);
            run_git(repo.path(), &["branch", "requested"]);
            let requested_sha =
                homeboy_test_support::git::output(repo.path(), &["rev-parse", "requested"]);
            std::fs::write(repo.path().join("payload.txt"), "configured\n")
                .expect("configured payload");
            run_git(repo.path(), &["commit", "-am", "configured", "-q"]);

            let mut component = Component::new(
                "plugin".to_string(),
                repo.path().display().to_string(),
                "plugins/plugin".to_string(),
                None,
            );
            component.extract_command = Some("unzip -o {{artifact}}".to_string());
            component.extensions = Some(HashMap::from([(
                "fixture-packager".to_string(),
                homeboy_core::component::ScopedExtensionConfig::default(),
            )]));
            let checkout = ExactRefCheckout::materialize(&component, "requested", None, None)
                .expect("materialize requested ref");
            checkout.verify().expect("verify requested ref");

            let mut config = base_deploy_config();
            config.requested_ref = Some("requested".to_string());
            config.force = true;
            let prepared = prepare_component_deployments(
                std::slice::from_ref(&checkout.component),
                &config,
                &Project::default(),
                "/srv/site",
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .expect("prepare exact-ref extension artifact");

            let artifact = prepared[0].artifact_path.as_ref().expect("artifact path");
            let file = std::fs::File::open(artifact).expect("open artifact");
            let mut archive = zip::ZipArchive::new(file).expect("read artifact");
            assert_eq!(
                std::io::read_to_string(archive.by_name("payload.txt").expect("payload entry"))
                    .expect("payload content"),
                "requested\n"
            );
            assert_eq!(
                prepared[0]
                    .config
                    .prepared_artifact
                    .as_ref()
                    .expect("prepared artifact")
                    .source_commit,
                requested_sha
            );
        });
    }

    #[test]
    fn exact_ref_preparation_preserves_duplicate_source_version_target_artifact_paths() {
        with_isolated_home(|_| {
            let repo = TempDir::new().expect("repo");
            run_git(repo.path(), &["init", "-q"]);
            run_git(repo.path(), &["config", "user.email", "test@example.com"]);
            run_git(repo.path(), &["config", "user.name", "Test"]);
            std::fs::create_dir_all(repo.path().join("source")).expect("source directory");
            std::fs::write(
                repo.path().join("source/plugin.txt"),
                "PluginVersion: 1.2.3\nPluginRelease: 1.2.3\n",
            )
            .expect("plugin source");
            std::fs::write(
                repo.path().join("source/release-set.txt"),
                "SetVersion: 1.2.3\nSetRelease: 1.2.3\nSetManifest: 1.2.3\n",
            )
            .expect("release-set source");
            let version_targets = |artifact_paths: bool| {
                serde_json::json!([
                    {"file": "source/plugin.txt", "pattern": "PluginVersion: ([0-9.]+)", "artifact_path": artifact_paths.then_some("wp-build.php")},
                    {"file": "source/plugin.txt", "pattern": "PluginRelease: ([0-9.]+)", "artifact_path": artifact_paths.then_some("wp-build.php")},
                    {"file": "source/release-set.txt", "pattern": "SetVersion: ([0-9.]+)", "artifact_path": artifact_paths.then_some("shared/release-set.json")},
                    {"file": "source/release-set.txt", "pattern": "SetRelease: ([0-9.]+)", "artifact_path": artifact_paths.then_some("shared/release-set.json")},
                    {"file": "source/release-set.txt", "pattern": "SetManifest: ([0-9.]+)", "artifact_path": artifact_paths.then_some("shared/release-set.json")},
                ])
            };
            let write_config = |artifact_paths| {
                std::fs::write(
                repo.path().join("homeboy.json"),
                serde_json::json!({
                    "id": "fixture",
                    "build_artifact": "build/fixture.zip",
                    "extract_command": if artifact_paths { "source-extract {{artifact}}" } else { "stale-extract {{artifact}}" },
                    "scripts": {"build": ["mkdir -p build/stage/shared && cp source/plugin.txt build/stage/wp-build.php && cp source/release-set.txt build/stage/shared/release-set.json && (cd build/stage && zip -qr ../fixture.zip .)"]},
                    "version_targets": version_targets(artifact_paths),
                })
                .to_string(),
            )
            .expect("portable config");
            };
            write_config(false);
            run_git(repo.path(), &["add", "."]);
            run_git(repo.path(), &["commit", "-q", "-m", "configured"]);
            let configured = homeboy_test_support::git::output(repo.path(), &["rev-parse", "HEAD"]);
            write_config(true);
            run_git(repo.path(), &["commit", "-am", "requested", "-q"]);
            run_git(repo.path(), &["branch", "requested"]);
            run_git(repo.path(), &["checkout", "-q", &configured]);

            let project = Project {
                id: "site".to_string(),
                components: vec![ProjectComponentAttachment {
                    id: "fixture".to_string(),
                    local_path: repo.path().display().to_string(),
                    remote_path: Some("plugins/fixture".to_string()),
                    ..ProjectComponentAttachment::default()
                }],
                component_overrides: HashMap::from([(
                    "fixture".to_string(),
                    homeboy_core::component::ComponentOverrideConfig {
                        build_artifact: Some("build/fixture.zip".to_string()),
                        extract_command: Some("project-extract {{artifact}}".to_string()),
                        hooks: HashMap::from([(
                            homeboy_extension_contract::HookEvent::PostDeploy,
                            vec!["project-hook".to_string()],
                        )]),
                        scopes: Some(homeboy_core::component::ScopeConfig {
                            deploy: Some(homeboy_core::component::CommandScopeConfig {
                                exclude: vec!["project-only".to_string()],
                                ..homeboy_core::component::CommandScopeConfig::default()
                            }),
                            ..homeboy_core::component::ScopeConfig::default()
                        }),
                        cli_path: Some("project-cli".to_string()),
                        ..homeboy_core::component::ComponentOverrideConfig::default()
                    },
                )]),
                ..Project::default()
            };
            let component = homeboy_core::project::resolve_project_component(&project, "fixture")
                .expect("resolve inline project attachment");
            assert!(component
                .version_targets
                .as_ref()
                .expect("configured targets")
                .iter()
                .all(|target| target.artifact_path.is_none()));

            let checkout =
                ExactRefCheckout::materialize(&component, "requested", None, Some(&project))
                    .expect("materialize requested ref");
            assert_eq!(checkout.component.remote_path, "plugins/fixture");
            assert_eq!(
                checkout.component.extract_command.as_deref(),
                Some("project-extract {{artifact}}")
            );
            assert_eq!(
                checkout.component.build_artifact.as_deref(),
                Some("build/fixture.zip")
            );
            assert_eq!(
                checkout
                    .component
                    .hooks
                    .get(&homeboy_extension_contract::HookEvent::PostDeploy),
                Some(&vec!["project-hook".to_string()])
            );
            assert_eq!(checkout.component.cli_path.as_deref(), Some("project-cli"));
            assert_eq!(
                checkout
                    .component
                    .scopes
                    .as_ref()
                    .and_then(|scopes| scopes.deploy.as_ref())
                    .map(|scope| scope.exclude.as_slice()),
                Some(["project-only".to_string()].as_slice())
            );
            assert_eq!(
                checkout
                    .component
                    .scripts
                    .as_ref()
                    .map(|scripts| scripts.build.len()),
                Some(1)
            );
            let mut config = base_deploy_config();
            config.requested_ref = Some("requested".to_string());
            config.force = true;
            let local_versions = HashMap::from([("fixture".to_string(), "1.2.3".to_string())]);
            let prepared = prepare_component_deployments(
                std::slice::from_ref(&checkout.component),
                &config,
                &project,
                "/srv/site",
                &local_versions,
                &HashMap::new(),
                &HashMap::new(),
            )
            .expect("every mapped version target must pass exact-ref ZIP preflight");

            let targets = prepared[0]
                .component
                .version_targets
                .as_deref()
                .expect("version targets");
            assert_eq!(targets.len(), 5);
            assert_eq!(targets[0].artifact_path.as_deref(), Some("wp-build.php"));
            assert_eq!(targets[1].artifact_path.as_deref(), Some("wp-build.php"));
            for target in &targets[2..] {
                assert_eq!(
                    target.artifact_path.as_deref(),
                    Some("shared/release-set.json")
                );
            }
        });
    }

    #[test]
    fn exact_ref_hydration_fixtures_build_concurrently_without_crossing_worktrees() {
        with_isolated_home(|_| {
            let barrier = Arc::new(Barrier::new(2));

            std::thread::scope(|scope| {
                for _ in 0..2 {
                    let barrier = Arc::clone(&barrier);
                    scope.spawn(move || exact_ref_preflight_fixture(Some(barrier)));
                }
            });
        });
    }

    fn exact_ref_preflight_fixture(barrier: Option<Arc<Barrier>>) {
        let repo = TempDir::new().expect("repo");
        let root = repo.path();
        let component_path = root.join("packages/plugin");
        std::fs::create_dir_all(&component_path).expect("component path");
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test"]);

        std::fs::write(component_path.join("target-marker.txt"), "target\n")
            .expect("target marker");
        std::fs::write(
            root.join("homeboy.json"),
            r#"{"id":"fixture-deps","deps":{
                "provider": "fixture-workspace",
                "commands": {
                    "install": {
                        "argv": ["sh", "-c", "mkdir -p packages/plugin/node_modules/.bin && printf '#!/bin/sh\\ncat target-marker.txt\\n' > packages/plugin/node_modules/.bin/fixture-tool && chmod +x packages/plugin/node_modules/.bin/fixture-tool"]
                    }
                }
            }}"#,
        )
        .expect("workspace dependency provider");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "target"]);
        run_git(root, &["branch", "target"]);

        std::fs::remove_file(component_path.join("target-marker.txt")).expect("remove target");
        std::fs::write(component_path.join("stale-marker.txt"), "stale\n").expect("stale marker");
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "stale"]);

        let stale_artifact = component_path.join("dist/plugin.zip");
        std::fs::create_dir_all(stale_artifact.parent().expect("artifact parent")).expect("dist");
        let stale_file = std::fs::File::create(&stale_artifact).expect("stale artifact");
        let mut stale_zip = zip::ZipWriter::new(stale_file);
        use std::io::Write;
        stale_zip
            .start_file(
                "plugin/stale-marker.txt",
                zip::write::FileOptions::default(),
            )
            .expect("stale entry");
        stale_zip.write_all(b"stale\n").expect("stale bytes");
        stale_zip.finish().expect("finish stale zip");

        let component = Component {
            id: "plugin".to_string(),
            local_path: component_path.to_string_lossy().to_string(),
            remote_path: "plugins/plugin".to_string(),
            build_artifact: Some(stale_artifact.to_string_lossy().to_string()),
            extract_command: Some("unzip -o {{artifact}}".to_string()),
            scripts: Some(ComponentScriptsConfig {
                build: vec![
                    "mkdir -p dist && node_modules/.bin/fixture-tool > dist/target-marker.txt && (cd dist && zip -q plugin.zip target-marker.txt)".to_string(),
                ],
                ..ComponentScriptsConfig::default()
            }),
            ..Component::default()
        };
        let checkout = ExactRefCheckout::materialize(&component, "target", None, None)
            .expect("materialize target ref");
        checkout.verify().expect("verify target ref");
        if let Some(barrier) = barrier {
            barrier.wait();
        }
        let hydration = checkout
            .hydrate_dependencies(false)
            .expect("hydrate the materialized workspace dependencies");
        assert_eq!(
            hydration
                .expect("workspace provider must be discovered")
                .component_path,
            Path::new(&checkout.component.local_path)
                .ancestors()
                .nth(2)
                .expect("repository root")
                .display()
                .to_string()
        );
        assert!(
            Path::new(&checkout.component.local_path)
                .join("node_modules/.bin/fixture-tool")
                .is_file(),
            "workspace dependency hydration must create the checkout-local build tool"
        );
        let mut config = base_deploy_config();
        config.requested_ref = Some("target".to_string());
        config.force = true;
        let prepared = prepare_component_deployments(
            std::slice::from_ref(&checkout.component),
            &config,
            &Project::default(),
            "/srv/site",
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("prepare exact-ref artifact");

        let artifact = prepared[0].artifact_path.as_ref().expect("artifact path");
        let file = std::fs::File::open(artifact).expect("open artifact");
        let mut archive = zip::ZipArchive::new(file).expect("read artifact");
        assert_eq!(
            std::io::read_to_string(archive.by_name("target-marker.txt").expect("target entry"))
                .expect("target content"),
            "target\n"
        );
        assert!(archive.by_name("stale-marker.txt").is_err());
        assert!(
            !Path::new(&component.local_path)
                .join("node_modules/.bin/fixture-tool")
                .exists(),
            "configured checkout must not supply the build tool"
        );
        assert!(
            !artifact.starts_with(&component.local_path),
            "the stale configured-checkout artifact must not be reused"
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_version_release_asset_keeps_release_identity_and_ignores_stale_local_zip() {
        with_isolated_home(|_| {
            let temp = TempDir::new().expect("temp dir");
            let component_path = temp.path().join("plugin");
            std::fs::create_dir_all(component_path.join("build")).expect("build dir");
            std::fs::write(component_path.join("plugin.php"), "Version: 1.6.0\n")
                .expect("source version");

            let stale_artifact = component_path.join("build/plugin.zip");
            write_versioned_zip(&stale_artifact, "plugin/plugin.php", "Version: 1.6.0\n");

            let release_artifact_path = temp.path().join("release-plugin.zip");
            write_versioned_zip(
                &release_artifact_path,
                "plugin/plugin.php",
                "Version: 1.7.0\n",
            );
            let release_bytes = std::fs::read(&release_artifact_path).expect("release bytes");
            let digest = crate::sha256_file(&release_artifact_path).expect("sha");
            const TAG_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
            let metadata = serde_json::json!({
                "tag_name": "v1.7.0",
                "assets": [{
                    "url": "https://api.github.com/repos/example/plugin/releases/assets/1",
                    "name": "plugin.zip",
                    "size": release_bytes.len(),
                    "digest": format!("sha256:{digest}"),
                }],
            });
            let _github = crate::test_support::OfflineGithub::with_binaries(
                "#!/bin/sh\necho fixture-token\n",
                &format!(
                    "#!/bin/sh\ncat >/dev/null\nwhile [ \"$#\" -gt 0 ]; do\n  \
                     case \"$1\" in\n    \
                     -o) cp '{}' \"$2\"; exit $? ;;\n    \
                     */releases/tags/v1.7.0) printf '%s' '{}'; exit 0 ;;\n    \
                     */git/ref/tags/v1.7.0) printf '%s\\n200' '{{\"object\":{{\"type\":\"commit\",\"sha\":\"{}\"}}}}'; exit 0 ;;\n  \
                     esac\n  shift\ndone\nexit 22\n",
                    release_artifact_path.display(),
                    metadata,
                    TAG_COMMIT,
                ),
            );

            run_git(&component_path, &["init", "-q"]);
            run_git(
                &component_path,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/example/plugin",
                ],
            );
            let component = Component {
                id: "plugin".to_string(),
                local_path: component_path.to_string_lossy().to_string(),
                remote_path: "plugins/plugin".to_string(),
                build_artifact: Some("build/plugin.zip".to_string()),
                extract_command: Some("unzip -o {{artifact}}".to_string()),
                version_targets: Some(vec![homeboy_core::component::VersionTarget {
                    file: "plugin.php".to_string(),
                    pattern: Some(r"Version:\s*([0-9.]+)".to_string()),
                    artifact_path: Some("plugin/plugin.php".to_string()),
                }]),
                ..Component::default()
            };
            let mut config = base_deploy_config();
            config.component_ids = vec!["plugin".to_string()];
            config.expected_version = Some("1.7.0".to_string());
            let mut store = ReleaseArtifactStore::default();
            let resolve = |config: &DeployConfig, store: &mut ReleaseArtifactStore| {
                resolve_release_artifacts_for_deploy(
                    std::slice::from_ref(&component),
                    &Project::default(),
                    config,
                    store,
                )
                .expect("resolve published release")
                .0
            };
            let default_release = resolve(&config, &mut store);
            config.skip_build = true;
            let releases = resolve(&config, &mut store);
            let release = &releases["plugin"];
            assert_eq!(release.sha256, digest);
            assert_eq!(release.path, default_release["plugin"].path);
            assert_eq!(release.commit.as_deref(), Some(TAG_COMMIT));

            // A version match alone does not make an ambient ZIP reusable.
            let unbound_component = Component {
                remote_url: Some("https://gitlab.com/example/plugin".to_string()),
                ..component.clone()
            };
            write_versioned_zip(&stale_artifact, "plugin/plugin.php", "Version: 1.7.0\n");
            let failures = prepare_component_deployments(
                &[unbound_component],
                &config,
                &Project::default(),
                "/srv/site",
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .err()
            .expect("reject an unbound ZIP even with the right embedded version");
            assert!(failures[0].warnings[1].contains("no durable provenance"));
            write_versioned_zip(&stale_artifact, "plugin/plugin.php", "Version: 1.6.0\n");

            let dry_run = run_dry_run_mode(
                std::slice::from_ref(&component),
                &HashMap::from([("plugin".to_string(), "1.6.0".to_string())]),
                &HashMap::new(),
                &Project::default(),
                "/srv/site",
                &DeployConfig {
                    dry_run: true,
                    ..config.clone()
                },
                &HashMap::new(),
            )
            .expect("dry-run plan");
            assert_eq!(
                dry_run.results[0].artifact_source,
                Some(DeployArtifactSource::ReleaseAsset)
            );
            // Plan-only mode never downloads or verifies the asset, so it must
            // keep reporting the local version instead of the requested one.
            assert_eq!(dry_run.results[0].local_version.as_deref(), Some("1.6.0"));

            let prepared = prepare_component_deployments(
                std::slice::from_ref(&component),
                &config,
                &Project::default(),
                "/srv/site",
                &HashMap::from([("plugin".to_string(), "1.6.0".to_string())]),
                &HashMap::new(),
                &releases,
            )
            .expect("prepare explicit-version release deploy");

            assert_eq!(
                prepared[0].artifact_source,
                Some(DeployArtifactSource::ReleaseAsset)
            );
            assert!(
                prepared[0].config.prepared_artifact.is_none(),
                "canonical release assets must not be rewritten into prepared_artifact inputs"
            );
            assert_eq!(
                prepared[0].artifact_path.as_deref(),
                Some(release.path.as_path())
            );
            assert_eq!(prepared[0].local_version.as_deref(), Some("1.7.0"));
            assert!(dry_run.results[0]
                .warnings
                .iter()
                .any(|warning| warning.contains("no durable provenance")));
            let deployed_bytes =
                std::fs::read(prepared[0].artifact_path.as_ref().expect("artifact path"))
                    .expect("prepared bytes");
            assert_eq!(
                deployed_bytes, release_bytes,
                "execution must use the resolved release asset instead of the stale local zip"
            );
        });
    }

    fn write_versioned_zip(path: &Path, entry: &str, contents: &str) {
        let file = std::fs::File::create(path).expect("zip file");
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(entry, zip::write::FileOptions::default())
            .expect("zip entry");
        use std::io::Write as _;
        zip.write_all(contents.as_bytes()).expect("zip contents");
        zip.finish().expect("zip finish");
    }

    #[test]
    fn deploy_preflight_preserves_preexisting_artifact_after_failed_build() {
        with_isolated_home(|_| {
            let dir = TempDir::new().expect("temp dir");
            let component = failing_build_artifact_component(
                "failing",
                &dir.path().to_string_lossy(),
                ".homeboy-build/plugin.zip",
            );
            let project = Project {
                id: "site".to_string(),
                ..Project::default()
            };
            let mut config = base_deploy_config();
            config.force = true;
            config.head = true;

            let (build_exit_code, build_error) =
                homeboy_core::extension::build::build_component(&component);
            assert_eq!(build_exit_code, Some(42));
            assert!(
                build_error.is_some(),
                "fixture build must fail before deploy cleanup can validate failure handling"
            );

            let failures = match prepare_component_deployments(
                &[component],
                &config,
                &project,
                "/srv/site",
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            ) {
                Ok(_) => panic!("failed build should abort preflight"),
                Err(failures) => failures,
            };

            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].build_exit_code, Some(42));
            assert!(
                dir.path().join(".homeboy-build/plugin.zip").exists(),
                "failed preparation must preserve an artifact that existed before it started"
            );
        });
    }
}
