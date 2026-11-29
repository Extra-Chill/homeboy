//! Top-level rig operations: `up`, `check`, `down`, `repair`, `status`, `snapshot`.
//!
//! Each function returns a report struct that the CLI layer serializes to
//! JSON. Reports are the contract — they should be stable across minor
//! homeboy versions.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::artifact_index::{self, RigRunArtifactIndex};

use super::capabilities::evaluate_requirements;
use super::dependency_materialization_cache::{CacheResult, DependencyMaterializationCache};
use super::expand::{expand_resources, expand_vars};
use super::lease::acquire_active_run_lease;
use super::lint::run_package_lint;
use super::pipeline::{
    cleanup_shared_paths, repair_shared_paths, run_command_step, run_pipeline_check_groups,
    run_pipeline_with_settings, run_prepare_requirement_steps, PipelineOutcome,
    PipelineStepOutcome, SharedPathRepair, SharedPathRepairStatus,
};
use super::resource_lifecycle::{
    dependency_materialization_cache_lifecycle_record, lifecycle_snapshot_lifecycle_records,
    rig_resource_lifecycle_index, RigResourceLifecycleOptions,
};
use super::service::{self, ServiceStatus};
use super::spec::{
    DependencyMaterializationOutputKind, PipelineStep, RigSpec, ServiceKind, SymlinkSpec,
    RIG_RESOURCE_CLASS_LIFECYCLE_SNAPSHOTS,
};
use super::state::{
    now_rfc3339, ComponentSnapshot, MaterializedRigState, RigState, RigStateSnapshot, RigStateStore,
};
use homeboy_core::engine::command::run_in_optional;
use homeboy_core::error::{Error, Result};
use homeboy_core::observation::{NewRunRecord, ObservationStore, RunStatus};
use homeboy_core::resource_lifecycle_index::{
    ResourceLifecycleIndex, ResourceLifecycleResourceStatus,
};

/// The outcome of one rig pipeline run.
///
/// `rig up`, `rig check` / `rig lint`, and fuzz preparation each reported these
/// five fields from their own declaration, with identical serde attributes and
/// no conversion between them. Three copies meant a field added for one command
/// compiled clean and silently never reached the other two, even though all
/// three serialize into the same `CommandReport<T>` envelope. One declaration
/// makes that a compile error instead.
///
/// The per-command aliases below are kept because the names are the readable
/// spelling at each call site and in `RigUpOutput` / `RigCheckOutput`.
#[derive(Debug, Clone, Serialize)]
pub struct RigPipelineReport {
    pub component_refs: BTreeMap<String, crate::ref_materialization::ComponentRefMaterialization>,
    pub rig_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub pipeline: PipelineOutcome,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_index: Option<RigRunArtifactIndex>,
}

/// Report from `rig up`.
pub type UpReport = RigPipelineReport;

/// Report from `rig check`.
pub type CheckReport = RigPipelineReport;

/// Report from a bench preparation pipeline.
#[derive(Debug, Clone, Serialize)]
pub struct BenchPrepareReport {
    pub rig_id: String,
    pub pipeline: PipelineOutcome,
    pub success: bool,
}

/// Report from a fuzz preparation pipeline.
pub type FuzzPrepareReport = RigPipelineReport;

/// Report from `rig down`.
#[derive(Debug, Clone, Serialize)]
pub struct DownReport {
    pub rig_id: String,
    pub stopped: Vec<String>,
    pub pipeline: Option<PipelineOutcome>,
    pub success: bool,
}

/// Report from `rig repair`.
///
/// Counters partition `resources` by status:
///
/// - `repaired` — drift this rig owned and corrected
/// - `unchanged` — already healthy
/// - `blocked` — drift that needs manual attention; fails the command
/// - `skipped` — declared resources `repair` deliberately does not manage
#[derive(Debug, Clone, Serialize)]
pub struct RepairReport {
    pub rig_id: String,
    pub resources: Vec<RepairResourceReport>,
    pub repaired: usize,
    pub unchanged: usize,
    pub blocked: usize,
    pub skipped: usize,
    pub success: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepairResourceReport {
    pub kind: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_target: Option<String>,
    pub status: String,
    /// Human-readable explanation of what repair did, or why it did not act.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `repaired` — drift this rig owned and corrected.
pub(crate) const REPAIR_STATUS_REPAIRED: &str = "repaired";
/// `unchanged` — the resource is already healthy.
pub(crate) const REPAIR_STATUS_UNCHANGED: &str = "unchanged";
/// `blocked` — drift repair refuses to touch; needs manual attention.
pub(crate) const REPAIR_STATUS_BLOCKED: &str = "blocked";
/// `skipped` — declared, but outside what `repair` manages.
pub(crate) const REPAIR_STATUS_SKIPPED: &str = "skipped";

/// Report from `rig status`.
#[derive(Debug, Clone, Serialize)]
pub struct RigStatusReport {
    pub component_refs: BTreeMap<String, crate::ref_materialization::ComponentRefMaterialization>,
    pub rig_id: String,
    pub description: String,
    /// Current component checkout resolution, independent of historical
    /// materialization resources.
    pub components: Vec<RigComponentStatusReport>,
    pub services: Vec<ServiceStatusReport>,
    pub symlinks: Vec<SymlinkStatusReport>,
    pub last_up: Option<String>,
    pub last_check: Option<String>,
    pub last_check_result: Option<String>,
    pub materialized: Option<MaterializedRigState>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RigComponentStatusReport {
    pub id: String,
    pub path: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
    pub freshness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatusReport {
    pub id: String,
    pub kind: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub log_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SymlinkStatusReport {
    pub link: String,
    pub expected_target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_target: Option<String>,
    pub state: SymlinkStatusState,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SymlinkStatusState {
    Ok,
    Missing,
    Drifted,
    BlockedByNonSymlink,
}

/// Materialize a rig: run the `up` pipeline, stash timestamp in state.
pub fn run_up(rig: &RigSpec) -> Result<UpReport> {
    run_up_with_refs(rig, &BTreeMap::new())
}

pub fn run_up_with_refs(rig: &RigSpec, overrides: &BTreeMap<String, String>) -> Result<UpReport> {
    run_up_with_refs_and_settings(rig, overrides, &[])
}

pub fn run_up_with_refs_and_settings(
    rig: &RigSpec,
    overrides: &BTreeMap<String, String>,
    settings: &[(String, String)],
) -> Result<UpReport> {
    crate::validate_rig_spec(rig)?;
    let (effective, component_refs) =
        crate::ref_materialization::materialize_components(rig, overrides)?;
    let rig = &effective;
    preflight_effective_component_checkouts(rig)?;
    // One rig run is one unit of work, so the entry point resolves the roots
    // once and the lease and observer both carry them for the rest of it
    // (#7505). The lease in particular must release into the same home it
    // acquired from, which only holds if it is handed this root.
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let _lease = acquire_active_run_lease(roots.config(), rig, "up")?;
    let state_store = RigStateStore::in_roots(&roots);
    let mut state = state_store.load(&rig.id)?;
    let previous_paths: BTreeMap<_, _> = state
        .component_refs
        .iter()
        .map(|(id, record)| (id, &record.worktree_path))
        .collect();
    let current_paths: BTreeMap<_, _> = component_refs
        .iter()
        .map(|(id, record)| (id, &record.worktree_path))
        .collect();
    if previous_paths != current_paths {
        // An idempotent service start must not keep serving the previous head.
        for id in rig
            .services
            .keys()
            .filter(|id| state.services.contains_key(*id))
        {
            service::stop(&state_store, rig, id)?;
        }
        state = state_store.load(&rig.id)?;
    }
    for id in state.component_refs.keys() {
        state.last_effective_components.remove(id);
    }
    for (id, record) in &component_refs {
        state.last_effective_components.insert(
            id.clone(),
            ComponentSnapshot {
                path: rig
                    .effective_component_paths
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| record.worktree_path.clone()),
                declared_path: None,
                sha: Some(record.head_sha.clone()),
                branch: None,
            },
        );
    }
    state.component_refs = component_refs.clone();
    state_store.save(&rig.id, &state)?;
    let observer = RigRunObserver::start(rig, "up", &roots);

    let execute = || {
        let outcome = run_pipeline_with_settings(&state_store, rig, "up", true, settings)?;

        if outcome.is_success() {
            let mut state = state_store.load(&rig.id)?;
            let materialized_at = now_rfc3339();
            let snapshot = snapshot_state(rig);
            state.last_up = Some(materialized_at.clone());
            state.materialized = Some(MaterializedRigState {
                rig_id: rig.id.clone(),
                materialized_at,
                resources: expand_resources(rig),
                components: snapshot.components,
            });
            state_store.save(&rig.id, &state)?;
        }

        Ok(UpReport {
            component_refs: component_refs.clone(),
            rig_id: rig.id.clone(),
            run_id: None,
            success: outcome.is_success(),
            pipeline: outcome,
            artifact_index: None,
        })
    };
    let mut result = match observer.as_ref() {
        Some(observer) => observer.with_command_context(execute),
        None => execute(),
    };

    let artifact_index = RigRunObserver::finish(
        observer.as_ref(),
        rig,
        result.as_ref().ok().map(|report| &report.pipeline),
        &result,
    );
    if let Ok(report) = result.as_mut() {
        report.run_id = observer.as_ref().map(|observer| observer.run_id.clone());
        report.artifact_index = artifact_index;
    }
    result
}

/// Run the `check` pipeline. Unlike `up`, does NOT fail-fast — reports every
/// failing check so the user can fix them all in one pass.
pub fn run_check(rig: &RigSpec) -> Result<CheckReport> {
    run_check_with_settings(rig, &[])
}

/// Run the `check` pipeline with invocation settings materialized as
/// `HOMEBOY_SETTINGS_<KEY>` env vars for command expansion/execution.
pub fn run_check_with_settings(
    rig: &RigSpec,
    settings: &[(String, String)],
) -> Result<CheckReport> {
    preflight_effective_component_checkouts(rig)?;
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let state_store = RigStateStore::in_roots(&roots);
    let observer = RigRunObserver::start(rig, "check", &roots);

    let execute = || {
        let requirements = evaluate_requirements(rig);
        let package_lint = run_package_lint(rig)?;
        let check_outcome =
            run_pipeline_with_settings(&state_store, rig, "check", false, settings)?;
        let outcome = merge_check_outcomes(vec![requirements, package_lint, check_outcome]);

        let mut state = state_store.load(&rig.id)?;
        state.last_check = Some(now_rfc3339());
        state.last_check_result =
            Some(if outcome.is_success() { "pass" } else { "fail" }.to_string());
        state_store.save(&rig.id, &state)?;

        Ok(CheckReport {
            component_refs: BTreeMap::new(),
            rig_id: rig.id.clone(),
            run_id: None,
            success: outcome.is_success(),
            pipeline: outcome,
            artifact_index: None,
        })
    };
    let mut result = match observer.as_ref() {
        Some(observer) => observer.with_command_context(execute),
        None => execute(),
    };

    let artifact_index = RigRunObserver::finish(
        observer.as_ref(),
        rig,
        result.as_ref().ok().map(|report| &report.pipeline),
        &result,
    );
    if let Ok(report) = result.as_mut() {
        report.run_id = observer.as_ref().map(|observer| observer.run_id.clone());
        report.artifact_index = artifact_index;
    }
    result
}

/// Run ONLY the env-independent rig package lint.
///
/// Unlike [`run_check`], this skips `evaluate_requirements` and the live
/// `check` probe pipeline (HTTP/command/file probes) entirely. It runs just the
/// `run_package_lint` walk/conflict/JSON/template-materialize checks, which
/// depend only on the package contents on disk — no component checkouts,
/// services, or network.
///
/// This is the CI-friendly entry point: in CI no component checkouts exist, so
/// `run_check`'s requirement step always fails, making it unusable as a pure
/// package linter. `run_lint` validates package structure with zero environment
/// dependencies.
///
/// Like [`run_check_groups`], it intentionally does not update `last_check`: a
/// package lint is not proof that the whole rig passed `homeboy rig check`.
pub fn run_lint(rig: &RigSpec) -> Result<CheckReport> {
    let outcome = run_package_lint(rig)?;

    Ok(CheckReport {
        component_refs: BTreeMap::new(),
        rig_id: rig.id.clone(),
        run_id: None,
        success: outcome.is_success(),
        pipeline: outcome,
        artifact_index: None,
    })
}

fn merge_check_outcomes(outcomes: Vec<PipelineOutcome>) -> PipelineOutcome {
    let mut steps = Vec::new();
    let mut passed = 0;
    let mut failed = 0;
    for outcome in outcomes {
        passed += outcome.passed;
        failed += outcome.failed;
        steps.extend(outcome.steps);
    }

    PipelineOutcome {
        name: "check".to_string(),
        passed,
        failed,
        steps,
    }
}

/// Run only the grouped check-pipeline steps required by a workload command.
///
/// This intentionally does not update `last_check`: the report is a scoped
/// command preflight, not proof that the whole rig passed `homeboy rig check`.
pub fn run_check_groups(rig: &RigSpec, groups: &[String]) -> Result<CheckReport> {
    run_check_groups_with_settings(rig, groups, &[])
}

/// Run grouped check-pipeline steps with invocation settings materialized as
/// `HOMEBOY_SETTINGS_<KEY>` env vars for command expansion/execution.
pub fn run_check_groups_with_settings(
    rig: &RigSpec,
    groups: &[String],
    settings: &[(String, String)],
) -> Result<CheckReport> {
    preflight_effective_component_checkouts(rig)?;
    // Boundary: one grouped rig check is one unit of work (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let state_store = RigStateStore::in_roots(&roots);
    let outcome = run_pipeline_check_groups(&state_store, rig, groups, false, settings)?;

    Ok(CheckReport {
        component_refs: BTreeMap::new(),
        rig_id: rig.id.clone(),
        run_id: None,
        success: outcome.is_success(),
        pipeline: outcome,
        artifact_index: None,
    })
}

/// Run rig-owned setup required before timed bench workloads.
///
/// Materialize dependencies before requirement or pipeline preparation. Rigs
/// without any declared preparation remain a no-op, and failed steps prevent
/// later setup and workload execution.
pub fn run_bench_prepare(
    rig: &RigSpec,
    settings: &[(String, String)],
) -> Result<Option<BenchPrepareReport>> {
    // Boundary: one bench prepare is one unit of work (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let state_store = RigStateStore::in_roots(&roots);
    let phase = "bench_prepare";
    // Persist dependency step outcomes and cache evidence on a completed rig
    // run, without creating an observation for rigs that have no dependencies.
    let observer = if rig.requirements.dependency_materialization.is_empty() {
        None
    } else {
        RigRunObserver::start(rig, phase, &roots)
    };
    let execute = || {
        let mut outcome = run_dependency_materialization_steps(rig, phase, settings);
        if outcome.is_success() {
            let requirements = run_prepare_requirement_steps(rig, phase, settings)?;
            outcome = merge_prepare_outcomes(phase, outcome, requirements);
        }
        if outcome.is_success() && rig.pipeline.contains_key(phase) {
            let pipeline = run_pipeline_with_settings(&state_store, rig, phase, true, settings)?;
            outcome = merge_prepare_outcomes(phase, outcome, pipeline);
        }
        Ok(outcome)
    };
    let result = match observer.as_ref() {
        Some(observer) => observer.with_command_context(execute),
        None => execute(),
    };
    RigRunObserver::finish(observer.as_ref(), rig, result.as_ref().ok(), &result);
    let outcome = result?;
    if outcome.steps.is_empty() && !rig.pipeline.contains_key(phase) {
        return Ok(None);
    }
    Ok(Some(BenchPrepareReport {
        rig_id: rig.id.clone(),
        success: outcome.is_success(),
        pipeline: outcome,
    }))
}

/// Run rig-owned setup required before fuzz workloads.
///
/// Missing `fuzz_prepare` pipelines are a no-op so existing rigs keep their
/// previous fuzz behavior. Declared steps fail fast because fuzz runs need the
/// same prepared runtime dependencies as the workload they exercise.
pub fn run_fuzz_prepare(
    rig: &RigSpec,
    settings: &[(String, String)],
) -> Result<Option<FuzzPrepareReport>> {
    if !rig.pipeline.contains_key("fuzz_prepare")
        && rig.requirements.dependency_materialization.is_empty()
    {
        return Ok(None);
    }
    // Boundary: one fuzz prepare is one unit of work (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let state_store = RigStateStore::in_roots(&roots);

    // Dependency-cache evidence must belong to a real, completed run rather
    // than depending on a caller to have installed a rig observer.
    let observer = RigRunObserver::start(rig, "fuzz_prepare", &roots);
    let execute = || {
        let dependency_outcome =
            run_dependency_materialization_steps(rig, "fuzz_prepare", settings);
        let pipeline_outcome =
            if dependency_outcome.is_success() && rig.pipeline.contains_key("fuzz_prepare") {
                run_pipeline_with_settings(&state_store, rig, "fuzz_prepare", true, settings)?
            } else {
                PipelineOutcome {
                    name: "fuzz_prepare".to_string(),
                    steps: Vec::new(),
                    passed: 0,
                    failed: 0,
                }
            };
        let outcome = merge_prepare_outcomes("fuzz_prepare", dependency_outcome, pipeline_outcome);
        Ok(FuzzPrepareReport {
            component_refs: BTreeMap::new(),
            rig_id: rig.id.clone(),
            run_id: None,
            success: outcome.is_success(),
            pipeline: outcome,
            artifact_index: None,
        })
    };
    let mut result = match observer.as_ref() {
        Some(observer) => observer.with_command_context(execute),
        None => execute(),
    };
    let artifact_index = RigRunObserver::finish(
        observer.as_ref(),
        rig,
        result.as_ref().ok().map(|report| &report.pipeline),
        &result,
    );
    if let Ok(report) = result.as_mut() {
        report.run_id = observer.as_ref().map(|observer| observer.run_id.clone());
        report.artifact_index = artifact_index;
    }
    result.map(Some)
}

fn run_dependency_materialization_steps(
    rig: &RigSpec,
    phase: &str,
    settings: &[(String, String)],
) -> PipelineOutcome {
    let mut steps = Vec::new();
    let mut passed = 0;
    let mut failed = 0;

    for step in super::normalize_dependency_materialization_steps(rig) {
        let label = if step.id.is_empty() {
            "dependency materialization".to_string()
        } else {
            format!("dependency materialization {}", step.id)
        };
        let result = materialize_dependency_step(rig, &step.spec, settings);
        match result {
            Ok(()) => {
                passed += 1;
                steps.push(PipelineStepOutcome {
                    kind: "dependency_materialization".to_string(),
                    label,
                    status: "pass".to_string(),
                    error: None,
                });
            }
            Err(error) => {
                failed += 1;
                steps.push(PipelineStepOutcome {
                    kind: "dependency_materialization".to_string(),
                    label,
                    status: "fail".to_string(),
                    error: Some(error.to_string()),
                });
                break;
            }
        }
    }

    PipelineOutcome {
        name: phase.to_string(),
        steps,
        passed,
        failed,
    }
}

fn materialize_dependency_step(
    rig: &RigSpec,
    step: &super::DependencyMaterializationStepSpec,
    settings: &[(String, String)],
) -> Result<()> {
    if dependency_outputs_satisfied(rig, step) {
        return Ok(());
    }

    let cache = DependencyMaterializationCache::new(rig, step, settings)?;
    if let Some(cache) = cache.as_ref() {
        if matches!(cache.restore()?, CacheResult::Hit { .. })
            && dependency_outputs_satisfied(rig, step)
        {
            return Ok(());
        }
    }

    if let Some(command) = step.command.as_deref() {
        let env: HashMap<String, String> = step
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        run_command_step(
            rig,
            command,
            dependency_step_cwd(rig, step).as_deref(),
            &env,
            settings,
        )?;
    } else if step.provider.is_some() {
        let component_id = step.component.as_deref().ok_or_else(|| {
            Error::rig_pipeline_failed(
                &rig.id,
                "dependency_materialization",
                format!(
                    "dependency materialization step '{}' declares provider but no component",
                    step.id
                ),
            )
        })?;
        let component = super::resolve_component(rig, component_id)?;
        let path = dependency_step_cwd(rig, step)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&component.local_path));
        homeboy_core::deps::install_for_resolved(&component, &path).map_err(|error| {
            Error::rig_pipeline_failed(
                &rig.id,
                "dependency_materialization",
                format!(
                    "dependency materialization step '{}' provider '{}' failed: {}",
                    step.id,
                    step.provider.as_deref().unwrap_or_default(),
                    error
                ),
            )
        })?;
    }

    let missing = missing_dependency_outputs(rig, step);
    if !missing.is_empty() {
        return Err(Error::rig_pipeline_failed(
            &rig.id,
            "dependency_materialization",
            format!(
                "dependency materialization step '{}' did not produce required outputs: {}",
                step.id,
                missing.join("; ")
            ),
        ));
    }

    if let Some(cache) = cache.as_ref() {
        cache.save()?;
    }

    Ok(())
}

fn dependency_outputs_satisfied(
    rig: &RigSpec,
    step: &super::DependencyMaterializationStepSpec,
) -> bool {
    !step.expected_outputs.is_empty()
        && step
            .expected_outputs
            .iter()
            .all(|output| missing_dependency_output(rig, step, output).is_none())
}

fn missing_dependency_outputs(
    rig: &RigSpec,
    step: &super::DependencyMaterializationStepSpec,
) -> Vec<String> {
    step.expected_outputs
        .iter()
        .filter(|output| output.required)
        .filter_map(|output| missing_dependency_output(rig, step, output))
        .collect()
}

fn missing_dependency_output(
    rig: &RigSpec,
    step: &super::DependencyMaterializationStepSpec,
    output: &super::DependencyMaterializationOutputSpec,
) -> Option<String> {
    let path = resolve_dependency_output_path(rig, step, &output.path);
    let ok = match output.kind {
        DependencyMaterializationOutputKind::File => path.is_file(),
        DependencyMaterializationOutputKind::Dir => path.is_dir(),
        DependencyMaterializationOutputKind::Path => path.exists(),
    };
    (!ok).then(|| {
        format!(
            "{} does not exist: {}",
            output_kind_label(output.kind),
            path.display()
        )
    })
}

pub(crate) fn resolve_dependency_output_path(
    rig: &RigSpec,
    step: &super::DependencyMaterializationStepSpec,
    path: &str,
) -> PathBuf {
    let expanded = expand_vars(rig, path);
    let output_path = PathBuf::from(&expanded);
    if output_path.is_absolute() {
        return output_path;
    }
    if let Some(cwd) = dependency_step_cwd(rig, step) {
        return PathBuf::from(cwd).join(output_path);
    }
    output_path
}

pub(crate) fn dependency_step_cwd(
    rig: &RigSpec,
    step: &super::DependencyMaterializationStepSpec,
) -> Option<String> {
    step.cwd
        .as_deref()
        .map(|cwd| expand_vars(rig, cwd))
        .or_else(|| {
            step.component
                .as_deref()
                .and_then(|component_id| super::resolve_component_path(rig, component_id).ok())
        })
}

fn output_kind_label(kind: DependencyMaterializationOutputKind) -> &'static str {
    match kind {
        DependencyMaterializationOutputKind::File => "file",
        DependencyMaterializationOutputKind::Dir => "dir",
        DependencyMaterializationOutputKind::Path => "path",
    }
}

fn merge_prepare_outcomes(
    name: &str,
    mut left: PipelineOutcome,
    right: PipelineOutcome,
) -> PipelineOutcome {
    left.steps.extend(right.steps);
    PipelineOutcome {
        name: name.to_string(),
        passed: left.passed + right.passed,
        failed: left.failed + right.failed,
        steps: left.steps,
    }
}

/// Tear down a rig with invocation settings available to resource expansion and
/// the `down` pipeline as `HOMEBOY_SETTINGS_<KEY>` env vars.
pub fn run_down_with_settings(rig: &RigSpec, settings: &[(String, String)]) -> Result<DownReport> {
    // Boundary: one rig teardown is one unit of work (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let state_store = RigStateStore::in_roots(&roots);
    let _lease = super::lease::acquire_active_run_lease_with_settings(
        roots.config(),
        rig,
        "down",
        settings,
    )?;
    let pipeline = if rig.pipeline.contains_key("down") {
        Some(run_pipeline_with_settings(
            &state_store,
            rig,
            "down",
            false,
            settings,
        )?)
    } else {
        None
    };

    cleanup_shared_paths(&state_store, rig)?;

    let mut stopped = Vec::new();
    for service_id in rig.services.keys() {
        service::stop(&state_store, rig, service_id)?;
        stopped.push(service_id.clone());
    }
    stopped.sort();

    let success = pipeline.as_ref().is_none_or(|p| p.is_success());
    let mut state = state_store.load(&rig.id)?;
    state.materialized = None;
    state_store.save(&rig.id, &state)?;

    Ok(DownReport {
        rig_id: rig.id.clone(),
        stopped,
        pipeline,
        success,
    })
}

/// Repair safe declared drift without running the heavy `up` pipeline.
///
/// Covered classes, all ownership-checked — repair never removes something
/// this rig did not create:
///
/// - `symlinks` — creates missing links, replaces drifted ones, refuses to
///   remove a real file or directory at the link path
/// - `shared_paths` — reuses the declared `ensure` / `cleanup` ops, so only
///   links this rig created and still owns are removed or relinked
/// - `services` — clears rig state for a recorded PID that is no longer alive
///   (`service::stop` is a no-op on a dead PID beyond dropping the record).
///   Repair never starts services and never signals adopted `external`
///   processes.
///
/// The remaining declared classes — `resources.exclusive`, `resources.paths`,
/// `resources.ports`, `resources.process_patterns` — are inspected read-only
/// and reported as `skipped` with the reason, so the coverage gap is visible in
/// the report rather than silently absent.
///
/// Live `lifecycle_snapshots` handles are reported the same way. They are the
/// one class repair deliberately refuses to touch even though it *could*
/// delete the record: the handle is opaque, so dropping it does not reap the
/// environment behind it — it only makes a live environment unreachable. A
/// handle no declared step still owns is reported `blocked`, because that is
/// drift needing manual attention, not something repair may silently discard.
pub fn run_repair(rig: &RigSpec) -> Result<RepairReport> {
    // Boundary: one rig repair is one unit of work (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let _lease = acquire_active_run_lease(roots.config(), rig, "repair")?;
    let state_store = RigStateStore::in_roots(&roots);
    let mut resources = Vec::new();

    for link in &rig.symlinks {
        resources.push(repair_symlink(rig, link)?);
    }
    resources.extend(repair_rig_shared_paths(&state_store, rig)?);
    resources.extend(repair_services(&state_store, rig)?);
    resources.extend(report_declared_resources(rig));
    resources.extend(report_lifecycle_snapshots(&state_store, rig)?);

    let mut repaired = 0;
    let mut unchanged = 0;
    let mut blocked = 0;
    let mut skipped = 0;
    for resource in &resources {
        match resource.status.as_str() {
            REPAIR_STATUS_REPAIRED => repaired += 1,
            REPAIR_STATUS_UNCHANGED => unchanged += 1,
            REPAIR_STATUS_BLOCKED => blocked += 1,
            REPAIR_STATUS_SKIPPED => skipped += 1,
            _ => {}
        }
    }

    Ok(RepairReport {
        rig_id: rig.id.clone(),
        success: blocked == 0,
        resources,
        repaired,
        unchanged,
        blocked,
        skipped,
    })
}

/// Repair declared shared paths through the shared-path ops.
fn repair_rig_shared_paths(
    state_store: &RigStateStore,
    rig: &RigSpec,
) -> Result<Vec<RepairResourceReport>> {
    Ok(repair_shared_paths(state_store, rig)?
        .into_iter()
        .map(|repair: SharedPathRepair| RepairResourceReport {
            kind: "shared_path".to_string(),
            path: repair.link,
            expected_target: Some(repair.target),
            previous_target: repair.previous_target,
            status: match repair.status {
                SharedPathRepairStatus::Repaired => REPAIR_STATUS_REPAIRED,
                SharedPathRepairStatus::Unchanged => REPAIR_STATUS_UNCHANGED,
                SharedPathRepairStatus::Blocked => REPAIR_STATUS_BLOCKED,
            }
            .to_string(),
            detail: repair.detail,
            error: repair.error,
        })
        .collect())
}

/// Reconcile declared services with live process state.
///
/// Only stale rig-recorded PIDs are repaired: the rig wrote that PID, the
/// process is gone, and the record is drift. Running services are left alone,
/// stopped services are reported (starting them is `up`'s job), and adopted
/// `external` services are never signalled — this rig does not own them.
fn repair_services(
    state_store: &RigStateStore,
    rig: &RigSpec,
) -> Result<Vec<RepairResourceReport>> {
    let mut service_ids = rig.services.keys().cloned().collect::<Vec<_>>();
    service_ids.sort();

    let mut reports = Vec::with_capacity(service_ids.len());
    for service_id in service_ids {
        let spec = &rig.services[&service_id];
        if spec.kind == ServiceKind::External {
            reports.push(service_resource(
                &service_id,
                REPAIR_STATUS_SKIPPED,
                None,
                "external services are adopted, not rig-managed; repair does not signal a process this rig did not start",
                None,
            ));
            continue;
        }

        match service::status(state_store, &rig.id, &service_id)? {
            ServiceStatus::Running(pid) => reports.push(service_resource(
                &service_id,
                REPAIR_STATUS_UNCHANGED,
                Some(pid.to_string()),
                "service is running",
                None,
            )),
            ServiceStatus::Stale(pid) => {
                // `stop` on a dead PID only drops the stale state record.
                service::stop(state_store, rig, &service_id)?;
                reports.push(service_resource(
                    &service_id,
                    REPAIR_STATUS_REPAIRED,
                    Some(pid.to_string()),
                    "cleared stale rig state for a process that is no longer running",
                    None,
                ));
            }
            ServiceStatus::Stopped => reports.push(service_resource(
                &service_id,
                REPAIR_STATUS_SKIPPED,
                None,
                "service is not running; repair does not start services — run `homeboy rig up`",
                None,
            )),
        }
    }
    Ok(reports)
}

fn service_resource(
    service_id: &str,
    status: &str,
    previous_target: Option<String>,
    detail: &str,
    error: Option<String>,
) -> RepairResourceReport {
    RepairResourceReport {
        kind: "service".to_string(),
        path: service_id.to_string(),
        expected_target: None,
        previous_target,
        status: status.to_string(),
        detail: Some(detail.to_string()),
        error,
    }
}

/// Read-only coverage report for the declarative `resources` block.
///
/// These classes have no ownership-safe repair without new infrastructure
/// (binding ports, signalling matched processes, or creating paths whose shape
/// the rig never declared). Reporting them keeps the gap tracked instead of
/// hidden behind a silent skip.
fn report_declared_resources(rig: &RigSpec) -> Vec<RepairResourceReport> {
    let mut reports = Vec::new();

    for token in &rig.resources.exclusive {
        reports.push(declared_resource(
            "rig_exclusive",
            expand_vars(rig, token),
            REPAIR_STATUS_SKIPPED,
            "exclusive resource tokens are lease-scoped; repair does not adjust rig leases",
        ));
    }

    for path in &rig.resources.paths {
        let expanded = expand_vars(rig, path);
        let candidate = Path::new(&expanded);
        let present = candidate.exists() || candidate.is_symlink();
        reports.push(declared_resource(
            "rig_path",
            expanded,
            if present {
                REPAIR_STATUS_UNCHANGED
            } else {
                REPAIR_STATUS_SKIPPED
            },
            if present {
                "declared resource path is present"
            } else {
                "declared resource path is missing; repair does not create paths the rig never described — run `homeboy rig up`"
            },
        ));
    }

    for port in &rig.resources.ports {
        reports.push(declared_resource(
            "rig_port",
            format!("tcp://localhost:{port}"),
            REPAIR_STATUS_SKIPPED,
            "port ownership is declarative; repair does not bind, probe, or reclaim ports",
        ));
    }

    for pattern in &rig.resources.process_patterns {
        reports.push(declared_resource(
            "rig_process_pattern",
            format!("process-pattern:{}", expand_vars(rig, pattern)),
            REPAIR_STATUS_SKIPPED,
            "process-pattern ownership is declarative; repair does not signal matched processes",
        ));
    }

    reports
}

/// Report every live lifecycle snapshot handle recorded in rig state.
///
/// Repair never reaps and never forgets a handle. Reaping means running a
/// `teardown` phase, which is a pipeline op the spec author declares — repair
/// does not execute pipeline steps. Forgetting means deleting the state record,
/// which would strand a live environment with no way to address it again. So
/// this class is report-only by construction, not by omission:
///
/// - a handle a declared `lifecycle` step still owns is `skipped`, with the
///   command that reaps it
/// - a handle no declared step owns any more is `blocked` — the rig captured an
///   environment and then lost the step that could tear it down
fn report_lifecycle_snapshots(
    state_store: &RigStateStore,
    rig: &RigSpec,
) -> Result<Vec<RepairResourceReport>> {
    let snapshots = state_store.load(&rig.id)?.lifecycle_snapshots;
    if snapshots.is_empty() {
        return Ok(Vec::new());
    }

    let owned = declared_lifecycle_step_keys(rig);

    Ok(snapshots
        .into_iter()
        .map(|(id, entry)| {
            let owns = owned.contains(&entry.step);
            RepairResourceReport {
                kind: RIG_RESOURCE_CLASS_LIFECYCLE_SNAPSHOTS.to_string(),
                path: format!("{}:{}", entry.snapshot.kind, id),
                expected_target: entry.snapshot.locator.clone(),
                previous_target: Some(entry.captured_at.clone()),
                status: if owns {
                    REPAIR_STATUS_SKIPPED.to_string()
                } else {
                    REPAIR_STATUS_BLOCKED.to_string()
                },
                detail: Some(if owns {
                    format!(
                        "live handle captured by lifecycle step '{}'; repair does not run pipeline phases — run the declared `teardown` step (`homeboy rig down`) to reap it",
                        entry.step
                    )
                } else {
                    format!(
                        "live handle captured by lifecycle step '{}', which the rig spec no longer declares; repair refuses to drop the record because that would strand the environment, not reap it",
                        entry.step
                    )
                }),
                error: (!owns).then(|| {
                    format!(
                        "orphaned lifecycle snapshot '{id}': no declared lifecycle step owns key '{}'",
                        entry.step
                    )
                }),
            }
        })
        .collect())
}

/// Ownership keys of every `lifecycle` step the rig declares, across all
/// pipelines. Computed with the same key function the executor uses so the two
/// cannot drift.
fn declared_lifecycle_step_keys(rig: &RigSpec) -> BTreeSet<String> {
    rig.pipeline
        .values()
        .flatten()
        .filter_map(|step| match step {
            PipelineStep::Lifecycle {
                step_id, component, ..
            } => Some(super::pipeline::lifecycle_step_key(
                step_id.as_deref(),
                component.as_deref(),
            )),
            _ => None,
        })
        .collect()
}

fn declared_resource(kind: &str, path: String, status: &str, detail: &str) -> RepairResourceReport {
    RepairResourceReport {
        kind: kind.to_string(),
        path,
        expected_target: None,
        previous_target: None,
        status: status.to_string(),
        detail: Some(detail.to_string()),
        error: None,
    }
}

fn repair_symlink(rig: &RigSpec, link: &SymlinkSpec) -> Result<RepairResourceReport> {
    let link_path = PathBuf::from(expand_vars(rig, &link.link));
    let target_path = PathBuf::from(expand_vars(rig, &link.target));
    let path = link_path.to_string_lossy().into_owned();
    let expected_target = target_path.to_string_lossy().into_owned();

    if let Some(parent) = link_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            Error::rig_pipeline_failed(
                &rig.id,
                "repair",
                format!("create parent of {}: {}", link_path.display(), e),
            )
        })?;
    }

    match std::fs::symlink_metadata(&link_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let current = std::fs::read_link(&link_path).map_err(|e| {
                Error::rig_pipeline_failed(
                    &rig.id,
                    "repair",
                    format!("read {}: {}", link_path.display(), e),
                )
            })?;
            let previous_target = current.to_string_lossy().into_owned();
            if current == target_path {
                return Ok(RepairResourceReport {
                    status: REPAIR_STATUS_UNCHANGED.to_string(),
                    detail: Some("symlink already points at its declared target".to_string()),
                    ..symlink_resource(path, expected_target, Some(previous_target), None)
                });
            }

            std::fs::remove_file(&link_path).map_err(|e| {
                Error::rig_pipeline_failed(
                    &rig.id,
                    "repair",
                    format!("remove drifted symlink {}: {}", link_path.display(), e),
                )
            })?;
            create_repair_symlink(rig, &target_path, &link_path)?;
            Ok(RepairResourceReport {
                status: REPAIR_STATUS_REPAIRED.to_string(),
                detail: Some("relinked drifted symlink to its declared target".to_string()),
                ..symlink_resource(path, expected_target, Some(previous_target), None)
            })
        }
        Ok(_) => Ok(RepairResourceReport {
            status: REPAIR_STATUS_BLOCKED.to_string(),
            detail: Some("link path holds a real file or directory".to_string()),
            ..symlink_resource(
                path,
                expected_target,
                None,
                Some("path exists and is not a symlink; repair will not remove it".to_string()),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            create_repair_symlink(rig, &target_path, &link_path)?;
            Ok(RepairResourceReport {
                status: REPAIR_STATUS_REPAIRED.to_string(),
                detail: Some("created missing declared symlink".to_string()),
                ..symlink_resource(path, expected_target, None, None)
            })
        }
        Err(e) => Err(Error::rig_pipeline_failed(
            &rig.id,
            "repair",
            format!("inspect {}: {}", link_path.display(), e),
        )),
    }
}

fn symlink_resource(
    path: String,
    expected_target: String,
    previous_target: Option<String>,
    error: Option<String>,
) -> RepairResourceReport {
    RepairResourceReport {
        kind: "symlink".to_string(),
        path,
        expected_target: Some(expected_target),
        previous_target,
        status: String::new(),
        detail: None,
        error,
    }
}

fn create_repair_symlink(rig: &RigSpec, target_path: &Path, link_path: &Path) -> Result<()> {
    create_symlink(target_path, link_path).map_err(|e| {
        Error::rig_pipeline_failed(
            &rig.id,
            "repair",
            format!(
                "create {} → {}: {}",
                link_path.display(),
                target_path.display(),
                e
            ),
        )
    })
}

#[cfg(unix)]
fn create_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn create_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "rig symlink repair is not supported on this platform (Unix only)",
    ))
}

/// Summarize current rig state (no mutations).
pub fn run_status(rig: &RigSpec) -> Result<RigStatusReport> {
    // Boundary: one rig status report is one unit of work (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let state_store = RigStateStore::in_roots(&roots);
    let state = state_store.load(&rig.id)?;
    let mut services = Vec::with_capacity(rig.services.len());

    for (id, spec) in &rig.services {
        let live = service::status(&state_store, &rig.id, id)?;
        let (status_str, pid) = match live {
            ServiceStatus::Running(pid) => ("running", Some(pid)),
            ServiceStatus::Stopped => ("stopped", None),
            ServiceStatus::Stale(pid) => ("stale", Some(pid)),
        };
        let started_at = state.services.get(id).and_then(|s| s.started_at.clone());
        let log_path = service::log_path(&state_store, &rig.id, id)?
            .to_string_lossy()
            .into_owned();
        services.push(ServiceStatusReport {
            id: id.clone(),
            kind: service_kind_label(spec.kind).to_string(),
            status: status_str.to_string(),
            pid,
            port: spec.port,
            log_path,
            started_at,
        });
    }
    services.sort_by(|a, b| a.id.cmp(&b.id));

    let mut symlinks = rig
        .symlinks
        .iter()
        .map(|link| symlink_status(rig, link))
        .collect::<Vec<_>>();
    symlinks.sort_by(|a, b| a.link.cmp(&b.link));

    let mut components = rig
        .components
        .iter()
        .map(|(id, component)| {
            component_status(
                rig,
                id,
                &component.path,
                state.last_effective_components.get(id),
            )
        })
        .collect::<Vec<_>>();
    components.sort_by(|a, b| a.id.cmp(&b.id));

    Ok(RigStatusReport {
        rig_id: rig.id.clone(),
        description: rig.description.clone(),
        components,
        services,
        symlinks,
        last_up: state.last_up,
        last_check: state.last_check,
        last_check_result: state.last_check_result,
        component_refs: state.component_refs,
        materialized: state.materialized,
    })
}

/// Validate every native managed component checkout before acquiring a rig
/// lease, opening an observation, or running a pipeline step.
pub fn preflight_effective_component_checkouts(rig: &RigSpec) -> Result<()> {
    for component in rig.components.values() {
        let path = expand_vars(rig, &component.path);
        let path = shellexpand::tilde(&path).into_owned();
        native_worktree_path(Path::new(&path))?;
    }
    Ok(())
}

/// Persist a caller-selected effective checkout for later status reporting.
pub fn record_effective_component_path(rig_id: &str, component_id: &str, path: &str) -> Result<()> {
    // Boundary: recording an effective checkout is one unit of work (#7505).
    let roots = homeboy_core::paths::PathRoots::from_environment()?;
    let state_store = RigStateStore::in_roots(&roots);
    let (sha, branch) = head_sha_and_branch(path);
    let mut state = state_store.load(rig_id)?;
    state.last_effective_components.insert(
        component_id.to_string(),
        ComponentSnapshot {
            path: path.to_string(),
            declared_path: None,
            sha,
            branch,
        },
    );
    state_store.save(rig_id, &state)
}

fn component_status(
    rig: &RigSpec,
    id: &str,
    declared_path: &str,
    last_effective: Option<&ComponentSnapshot>,
) -> RigComponentStatusReport {
    let declared = shellexpand::tilde(&expand_vars(rig, declared_path)).into_owned();
    let (path, source) = match last_effective {
        Some(snapshot) if snapshot.path != declared => {
            (snapshot.path.clone(), "last_override".to_string())
        }
        _ => (declared, "installed_default".to_string()),
    };
    match native_worktree_path(Path::new(&path)) {
        Ok(Some(record)) => RigComponentStatusReport {
            id: id.to_string(),
            path: record.worktree_path,
            source: "native_registry".to_string(),
            r#ref: Some(record.branch),
            freshness: "current".to_string(),
            error: None,
        },
        Ok(None) => {
            let (_, branch) = head_sha_and_branch(&path);
            RigComponentStatusReport {
                id: id.to_string(),
                path,
                source,
                r#ref: branch,
                freshness: "unmanaged".to_string(),
                error: None,
            }
        }
        Err(error) => {
            let (_, branch) = head_sha_and_branch(&path);
            RigComponentStatusReport {
                id: id.to_string(),
                path,
                source: "native_registry".to_string(),
                r#ref: branch,
                freshness: "stale".to_string(),
                error: Some(error.message),
            }
        }
    }
}

fn native_worktree_path(path: &Path) -> Result<Option<homeboy_core::worktree::TaskWorktreeRecord>> {
    let requested = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    Ok(homeboy_core::worktree::list()?
        .worktrees
        .into_iter()
        .find(|record| {
            record.state == homeboy_core::worktree::TaskWorktreeState::Active
                && Path::new(&record.worktree_path)
                    .canonicalize()
                    .unwrap_or_else(|_| PathBuf::from(&record.worktree_path))
                    == requested
        }))
}

fn symlink_status(rig: &RigSpec, link: &super::spec::SymlinkSpec) -> SymlinkStatusReport {
    let link_path = PathBuf::from(expand_vars(rig, &link.link));
    let target_path = PathBuf::from(expand_vars(rig, &link.target));
    let link_display = link_path.to_string_lossy().into_owned();
    let expected_target = target_path.to_string_lossy().into_owned();

    match std::fs::symlink_metadata(&link_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let actual = std::fs::read_link(&link_path).ok();
            let state = if actual.as_ref() == Some(&target_path) {
                SymlinkStatusState::Ok
            } else {
                SymlinkStatusState::Drifted
            };
            SymlinkStatusReport {
                link: link_display,
                expected_target,
                actual_target: actual.map(|path| path.to_string_lossy().into_owned()),
                state,
            }
        }
        Ok(_) => SymlinkStatusReport {
            link: link_display,
            expected_target,
            actual_target: None,
            state: SymlinkStatusState::BlockedByNonSymlink,
        },
        Err(_) => SymlinkStatusReport {
            link: link_display,
            expected_target,
            actual_target: None,
            state: SymlinkStatusState::Missing,
        },
    }
}

fn service_kind_label(kind: ServiceKind) -> &'static str {
    match kind {
        ServiceKind::HttpStatic => "http-static",
        ServiceKind::Command => "command",
        ServiceKind::External => "external",
    }
}

/// Capture the current state of every component in a rig.
///
/// Resolves each `ComponentSpec.path` (with `${env.X}` / `${components.X}`
/// / `~` expansion), then queries git for HEAD SHA and current branch.
/// Components whose paths aren't git repos are still included with `sha`
/// / `branch` set to `None` — bench results should still record they were
/// part of the rig at measurement time.
pub fn snapshot_state(rig: &RigSpec) -> RigStateSnapshot {
    let mut components = BTreeMap::new();
    for (id, comp) in &rig.components {
        let expanded = expand_vars(rig, &comp.path);
        let resolved = rig
            .effective_component_paths
            .get(id)
            .cloned()
            .unwrap_or_else(|| shellexpand::tilde(&expanded).into_owned());
        let (sha, branch) = head_sha_and_branch(&resolved);
        components.insert(
            id.clone(),
            ComponentSnapshot {
                path: resolved,
                declared_path: None,
                sha,
                branch,
            },
        );
    }
    RigStateSnapshot {
        rig_id: rig.id.clone(),
        captured_at: now_rfc3339(),
        components,
    }
}

/// Look up the HEAD SHA and current branch for a path on disk.
///
/// Returns `(None, None)` for paths that aren't git repos. Used by both rig
/// snapshotting and effective-path overrides so persisted snapshots always
/// describe the checkout that was actually exercised.
pub fn head_sha_and_branch(path: &str) -> (Option<String>, Option<String>) {
    let sha = run_in_optional(path, "git", &["rev-parse", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let branch = run_in_optional(path, "git", &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    (sha, branch)
}

struct RigRunObserver {
    store: ObservationStore,
    /// Rig state for this run, bound to the same home as `store`.
    ///
    /// The observer already spans the whole run; giving it the state store keeps
    /// the run's observation records and its rig state in one home (#7505).
    state_store: RigStateStore,
    run_id: String,
    command: String,
    artifact_manifest: tempfile::NamedTempFile,
}

impl RigRunObserver {
    /// The observer carries the store for the whole run, and
    /// [`Self::record_resource_lifecycle_index`] derives the dependency-cache
    /// root from it. Opening ambiently here left that store unrooted, so the
    /// cache lookup fell through to its own environment read every time — two
    /// resolutions that only agreed by coincidence (#7505).
    fn start(rig: &RigSpec, command: &str, roots: &homeboy_core::paths::PathRoots) -> Option<Self> {
        let store = ObservationStore::open_initialized_in_roots(roots).ok()?;
        let artifact_manifest = tempfile::NamedTempFile::new().ok()?;
        let cwd = std::env::current_dir().ok();
        let run = store
            .start_run(
                NewRunRecord::builder("rig")
                    .command(format!("rig.{command}"))
                    .optional_cwd_path(cwd.as_deref())
                    .current_homeboy_version()
                    .rig_id(rig.id.clone())
                    .metadata(rig_observation_metadata(rig, command, None, None, None))
                    .build(),
            )
            .ok()?;

        Some(Self {
            store,
            state_store: RigStateStore::in_roots(roots),
            run_id: run.id,
            command: command.to_string(),
            artifact_manifest,
        })
    }

    fn with_command_context<T>(&self, operation: impl FnOnce() -> T) -> T {
        crate::local_artifact::with_registration_context(
            &self.run_id,
            self.artifact_manifest.path(),
            operation,
        )
    }

    fn finish<T>(
        observer: Option<&Self>,
        rig: &RigSpec,
        pipeline: Option<&PipelineOutcome>,
        result: &Result<T>,
    ) -> Option<RigRunArtifactIndex> {
        let observer = observer?;
        let status = match result {
            Ok(_) if pipeline.is_some_and(PipelineOutcome::is_success) => RunStatus::Pass,
            Ok(_) => RunStatus::Fail,
            Err(_) => RunStatus::Error,
        };
        let error = result.as_ref().err().map(ToString::to_string);
        let state = observer.state_store.load(&rig.id).ok();
        let metadata =
            rig_observation_metadata(rig, &observer.command, state, pipeline, error.as_deref());
        observer.record_registered_artifacts();
        let _ = observer
            .store
            .finish_run(&observer.run_id, status, Some(metadata));
        observer.record_resource_lifecycle_index(rig, status, pipeline);
        artifact_index::for_completed_rig_run(
            &observer.store,
            rig,
            &observer.run_id,
            status.as_str(),
            pipeline,
        )
    }

    fn record_registered_artifacts(&self) {
        let Ok(artifacts) =
            crate::local_artifact::read_registrations(&self.run_id, self.artifact_manifest.path())
        else {
            return;
        };
        for (registration_index, artifact) in artifacts.into_iter().enumerate() {
            let mut metadata = serde_json::json!({
                "source": "rig_command_registration",
                "source_path": artifact.path,
                "source_type": artifact.artifact_type,
                "registration_index": registration_index,
            });
            if let Some(schema) = artifact.schema {
                metadata["schema"] = serde_json::Value::String(schema);
            }
            if artifact.artifact_type == "directory" {
                let _ = self.store.record_directory_artifact_with_metadata(
                    &self.run_id,
                    &artifact.kind,
                    &artifact.path,
                    metadata,
                );
            } else {
                let _ = self.store.record_artifact_with_metadata(
                    &self.run_id,
                    &artifact.kind,
                    &artifact.path,
                    metadata,
                );
            }
        }
    }

    fn record_resource_lifecycle_index(
        &self,
        rig: &RigSpec,
        status: RunStatus,
        pipeline: Option<&PipelineOutcome>,
    ) {
        let resources = match self.command.as_str() {
            "up" if status == RunStatus::Pass => super::expand::expand_resources(rig),
            "up" => super::expand::expand_resources(rig),
            "check" | "bench_prepare" | "fuzz_prepare" => super::expand::expand_resources(rig),
            "down" => self
                .state_store
                .load(&rig.id)
                .ok()
                .and_then(|state| {
                    state
                        .materialized
                        .map(|materialized| materialized.resources)
                })
                .unwrap_or_else(|| super::expand::expand_resources(rig)),
            _ => return,
        };
        let cache_enabled = rig
            .requirements
            .dependency_materialization
            .iter()
            .any(|step| !step.cache_key_inputs.is_empty() && !step.expected_outputs.is_empty());
        // Live lifecycle snapshot handles are produced at run time, not
        // declared, so they are read back from state rather than from the spec.
        let snapshots = self
            .state_store
            .load(&rig.id)
            .map(|state| state.lifecycle_snapshots)
            .unwrap_or_default();
        if resources.is_empty() && !cache_enabled && snapshots.is_empty() {
            return;
        }

        let lifecycle_status = match self.command.as_str() {
            "up" if status == RunStatus::Pass => ResourceLifecycleResourceStatus::Active,
            "up" => ResourceLifecycleResourceStatus::Failed,
            "check" => ResourceLifecycleResourceStatus::Declared,
            "bench_prepare" | "fuzz_prepare" if status == RunStatus::Pass => {
                ResourceLifecycleResourceStatus::Active
            }
            "bench_prepare" | "fuzz_prepare" => ResourceLifecycleResourceStatus::Failed,
            "down" if status == RunStatus::Pass => ResourceLifecycleResourceStatus::Cleaned,
            "down" => ResourceLifecycleResourceStatus::CleanupPending,
            _ => return,
        };
        let mut options = RigResourceLifecycleOptions::new(&self.run_id, lifecycle_status);
        if let Some(cleanup) = &rig.lifecycle.cleanup {
            options.cleanup_intent = cleanup.resource_cleanup_intent();
        }
        let mut index = rig_resource_lifecycle_index(&rig.id, &resources, options.clone());
        if cache_enabled {
            // The cache root belongs to the same home as the store this index
            // is recorded into. Only an ambiently-opened store has no better
            // answer than the environment (#7505).
            let ambient;
            let data_root = match self.store.data_root() {
                Some(root) => Some(root),
                None => match homeboy_core::paths::PathRoots::from_environment() {
                    Ok(roots) => {
                        ambient = roots;
                        Some(ambient.data())
                    }
                    Err(_) => None,
                },
            };
            if let Some(root) =
                data_root.map(super::dependency_materialization_cache::cache_root_in_roots)
            {
                index
                    .resources
                    .push(dependency_materialization_cache_lifecycle_record(
                        &options, &root,
                    ));
            }
        }
        // One record per live handle, so a run that dies before its `teardown`
        // phase leaves a reapable trail instead of an orphaned environment.
        index.resources.extend(lifecycle_snapshot_lifecycle_records(
            &rig.id,
            &resources,
            &options,
            snapshots.iter(),
        ));
        if index.resources.is_empty() || index.validate().is_err() {
            return;
        }

        let _ = self.write_resource_lifecycle_index_artifact(&index, pipeline);
    }

    fn write_resource_lifecycle_index_artifact(
        &self,
        index: &ResourceLifecycleIndex,
        pipeline: Option<&PipelineOutcome>,
    ) -> Result<()> {
        // Staged under the artifact root, not `std::env::temp_dir()`. The
        // record-then-unlink below is the only thing that ever removed this
        // file, so a crash between the write and the unlink leaked it to a path
        // with no owner record, no pin, and no cleanup category (#11128).
        // Recording it also copies it into the artifact root, so resolving the
        // root here fails no case that would otherwise have succeeded.
        let directory = homeboy_core::artifacts::root()?.join("rig-resource-lifecycle");
        fs::create_dir_all(&directory).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create {}", directory.display())),
            )
        })?;
        let path = directory.join(format!(
            "homeboy-rig-resource-lifecycle-{}-{}.json",
            self.run_id,
            std::process::id()
        ));
        let json = serde_json::to_vec_pretty(index).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize rig resource lifecycle index".to_string()),
            )
        })?;
        fs::write(&path, json).map_err(|error| {
            Error::internal_io(error.to_string(), Some(format!("write {}", path.display())))
        })?;
        let record = self.store.record_artifact_with_metadata(
            &self.run_id,
            "rig_resource_lifecycle_index",
            &path,
            serde_json::json!({
                "resource_lifecycle_index": index,
                "pipeline": pipeline,
            }),
        );
        let _ = fs::remove_file(path);
        record.map(|_| ())
    }
}

fn rig_observation_metadata(
    rig: &RigSpec,
    command: &str,
    state: Option<RigState>,
    pipeline: Option<&PipelineOutcome>,
    error: Option<&str>,
) -> serde_json::Value {
    let source = super::install::read_source_metadata(&rig.id);
    serde_json::json!({
        "rig_id": rig.id,
        "command": command,
        "rig_source": source.as_ref().map(|source| &source.source),
        "rig_revision": source.as_ref().and_then(|source| source.source_revision.as_deref()),
        "source": source,
        "state": state,
        "component_snapshot": snapshot_state(rig),
        "pipeline": pipeline,
        "error": error,
    })
}

#[cfg(test)]
#[path = "../../../tests/core/rig/runner_test.rs"]
mod runner_test;

#[cfg(test)]
#[path = "../../../tests/core/rig/runner_observation_test.rs"]
mod runner_observation_test;
