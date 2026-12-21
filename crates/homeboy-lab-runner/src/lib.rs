use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use homeboy_agents::agent_task_secrets;
use homeboy_core::config::{self, ConfigEntity};
use homeboy_core::defaults;
use homeboy_core::error::{Error, Result};
use homeboy_core::output::{BatchResult, CreateOutput, CreateResult, MergeOutput, MergeResult};
use homeboy_core::server::{self, RunnerPolicy, RunnerSecretEnvRef, RunnerSettings, ServerRunner};

// agent_task_lifecycle_event is pure core logic (job-events -> lifecycle events)
// that was mis-filed under runner. It now lives in agent_task_lifecycle; re-
// exported here so runner-internal `super::agent_task_lifecycle_event` /
// `crate::agent_task_lifecycle_event` call sites resolve unchanged.
pub(crate) use homeboy_agents::agent_task_lifecycle::agent_task_lifecycle_event;
// The cook/dispatch counterpart of `agent_task_lifecycle_event`: turns a
// runner terminal result into a typed, contract-keyed handoff event so the
// controller stops depending on the offloaded command's output format (#7530).
pub(crate) use homeboy_agents::agent_task_lifecycle::agent_task_handoff_event;
mod admission_fence;
mod apply;
pub mod artifact_attach;
mod availability_provider;
mod broker_http;
mod cancellable_sleep;
pub mod dev_run;
mod host_runner;
pub use homeboy_core::broker_auth::{
    broker_submit_token_for_runner, broker_token_from_env, extract_bearer_token,
    store_path as broker_auth_store_path, BrokerAuthGrant, BrokerAuthStore, BrokerCredential,
    BrokerScope, MintedCredential, BROKER_TOKEN_ENV, BROKER_TOKEN_HEADER,
};
mod capabilities;
mod cli_resolver;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: test_support::ThreadHeap = test_support::ThreadHeap;
pub use cli_resolver::{
    resolve_agent_task_dispatch, resolve_command_label, resolve_lab_runner_hint,
    set_agent_task_dispatch_resolver, set_command_label_resolver, set_gate_runner_resolver,
    set_lab_runner_hint_provider, LabRunnerHint,
};
mod command_path;
mod connection;
mod continuation_provider;
pub mod controller_fallback_projection;
mod controller_identity;
mod daemon_exec_driver;
mod daemon_health;
mod daemon_http_get;
mod daemon_repair;
pub use daemon_repair::codes as daemon_repair_codes;
mod discovery;
pub use discovery::RunnerDiscoveryService;
mod environment_placement;
pub use environment_placement::select_environment_runner;
pub mod direct_lab_handoff;
mod evidence;
mod execution;
mod execution_bundle;
mod extension_materialization;
pub mod gate_transport;
pub mod lab_staging_controller;
pub mod runner_staging_operation;
pub mod runner_staging_store;
/// The complete read-only admission projection for a runner. Command surfaces
/// enrich this snapshot with their own diagnostics but must not recalculate
/// compatibility or rotation safety from a partial observation.
#[derive(Debug)]
pub struct RunnerAdmissionSnapshot {
    pub status: RunnerStatusReport,
    pub summary: RunnerAdmissionSummary,
}

/// Redacted identities configured in a runner's `secret_env` map. This
/// intentionally exposes names only; credential values remain runner-owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerSecretIdentityInventory {
    pub runner_id: String,
    pub identities: std::collections::BTreeSet<String>,
}

/// Read the selected runner's configured secret identities without resolving
/// or exposing any credential values.
pub fn runner_secret_identity_inventory(runner_id: &str) -> Result<RunnerSecretIdentityInventory> {
    let runner = load(runner_id)?;
    Ok(RunnerSecretIdentityInventory {
        runner_id: runner_id.to_string(),
        identities: runner.secret_env.keys().cloned().collect(),
    })
}

/// Runner-owned inputs to the readiness verdict: configured capacity, whether
/// the Homeboy runtime is ready, and the exact-version policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunnerAdmissionPolicy {
    pub capacity: Option<usize>,
    pub capabilities_ready: bool,
    pub exact_version: bool,
}

/// Which readiness verdict a [`RunnerAdmissionSnapshot`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerAdmissionReadiness {
    /// Only the observation summary; no configured readiness verdict.
    Observation,
    /// The runner's configured capacity and version policy, with the Homeboy
    /// runtime readiness probed when the status did not already prove it.
    Configured,
    /// A caller-supplied policy.
    Policy(RunnerAdmissionPolicy),
}

impl RunnerAdmissionReadiness {
    fn resolve(
        self,
        status: &RunnerStatusReport,
        deadline: Option<std::time::Instant>,
    ) -> Option<RunnerAdmissionPolicy> {
        match self {
            Self::Observation => None,
            Self::Policy(policy) => Some(policy),
            Self::Configured => Some(RunnerAdmissionPolicy::configured(
                load(&status.runner_id).ok().as_ref(),
                status,
                deadline,
            )),
        }
    }
}

impl RunnerAdmissionPolicy {
    /// The runner's configured capacity and version policy. A status that
    /// observed the configured Homeboy binary's build identity has already
    /// executed it on the runner; only otherwise probe its capabilities.
    fn configured(
        runner: Option<&Runner>,
        status: &RunnerStatusReport,
        deadline: Option<std::time::Instant>,
    ) -> Self {
        let capabilities_ready = status.configured_job_binary_build_identity.is_some()
            || match deadline {
                Some(deadline) => runner_capability_inventory_until(&status.runner_id, deadline),
                None => runner_capability_inventory(&status.runner_id),
            }
            .is_ok_and(|inventory| !inventory.runtime_ids.is_empty());
        Self {
            capacity: runner.and_then(|runner| runner.settings.concurrency_limit),
            capabilities_ready,
            exact_version: runner.is_some_and(|runner| {
                lab::offload::metadata::require_exact_runner_version(&runner.settings)
            }),
        }
    }
}

/// Observe a runner once under an optional caller-owned deadline (default: the
/// read-only probe timeout), then derive every admission fact from that
/// status. Every remote observation receives only the budget that remains.
pub fn runner_admission_snapshot(
    runner_id: &str,
    deadline: Option<std::time::Instant>,
    readiness: RunnerAdmissionReadiness,
) -> Result<RunnerAdmissionSnapshot> {
    let deadline = deadline
        .unwrap_or_else(|| std::time::Instant::now() + readonly_probe::readonly_probe_timeout());
    let status = connection::status_until(runner_id, deadline)?;
    let policy = readiness.resolve(&status, Some(deadline));
    let mut snapshot = project_runner_admission(status, policy);
    if snapshot.summary.accepting_jobs {
        let runner = load(runner_id)?;
        if let Some(root) = runner.workspace_root.as_deref() {
            if let Err(error) = workspace::require_runner_workspace_disk_headroom(&runner, root) {
                snapshot.summary.accepting_jobs = false;
                snapshot
                    .summary
                    .reasons
                    .push(homeboy_core::lab_capacity::WORKSPACE_DISK_PRESSURE.into());
                snapshot.summary.next_action = Some(error.message);
            }
        }
    }
    Ok(snapshot)
}

/// The one runner admission projection from an already-observed status
/// report. `accepts_jobs`, `reasons` and `readiness_state` come from
/// [`runner_readiness_for_status`], the same projection Lab admission,
/// placement and offload use, so status cannot report a runner as accepting
/// while admission refuses it.
pub fn runner_admission_snapshot_for_status(
    status: RunnerStatusReport,
    readiness: RunnerAdmissionReadiness,
) -> RunnerAdmissionSnapshot {
    let policy = readiness.resolve(&status, None);
    project_runner_admission(status, policy)
}

fn project_runner_admission(
    status: RunnerStatusReport,
    policy: Option<RunnerAdmissionPolicy>,
) -> RunnerAdmissionSnapshot {
    let mut summary = status.admission_summary();
    if let Some(policy) = policy {
        let readiness = runner_readiness_for_status(&status, &policy);
        let accepts_jobs = !readiness.available_runner_ids.is_empty();
        summary.accepting_jobs &= accepts_jobs;
        summary.accepts_jobs = Some(accepts_jobs);
        summary.reasons = readiness.reasons;
        summary.readiness_state = Some(readiness.state.as_str().to_string());
    }
    RunnerAdmissionSnapshot { status, summary }
}

/// The one runner readiness function. Lab admission, placement, offload,
/// `runner status` and `runner list`'s `admission=` column all derive from it.
pub fn runner_readiness_for_status(
    status: &RunnerStatusReport,
    policy: &RunnerAdmissionPolicy,
) -> LabRunnerReadiness {
    lab_runner_readiness_from_candidates(
        Some(&status.runner_id),
        vec![lab_runner_admission_candidate(
            &status.runner_id,
            status,
            policy,
        )],
    )
}

/// The single-runner availability verdict (accepts, reasons) of the same
/// projection [`runner_readiness_for_status`] aggregates. Placement and the
/// Lab offload dispatch gate refuse with these reasons.
pub fn runner_admission_availability(
    status: &RunnerStatusReport,
    policy: &RunnerAdmissionPolicy,
) -> RunnerAvailability {
    lab_runner_admission_candidate(&status.runner_id, status, policy).availability()
}

impl RunnerAdmissionSnapshot {
    /// The `runner list` `admission=` label for a snapshot that carries the
    /// shared readiness verdict.
    pub fn admission_label(&self) -> String {
        let summary = &self.summary;
        // A recent failed job observation keeps an accepting runner degraded; a
        // current one explains why it is not accepting.
        let observing_now = self
            .status
            .daemon_freshness
            .as_ref()
            .is_some_and(|freshness| freshness.is_observation_unavailable());
        if summary
            .pressure
            .as_ref()
            .is_some_and(|pressure| pressure.admission_reason.is_some())
        {
            return "pressure".to_string();
        }
        match summary.degraded.as_deref() {
            Some(reason) if summary.accepting_jobs || observing_now => {
                format!("degraded: {reason}")
            }
            _ if summary.accepting_jobs => "accepting".to_string(),
            _ if summary.readiness_state.as_deref()
                == Some(LabRunnerReadinessState::ReadinessUnobserved.as_str()) =>
            {
                LabRunnerReadinessState::ReadinessUnobserved
                    .as_str()
                    .to_string()
            }
            _ => "blocked".to_string(),
        }
    }
}

pub mod auto_placement_reconnect;
mod git_dependency_materialization;
mod homeboy_refresh;
mod job_preparation;
mod lab;
mod lab_apply;
mod lab_args;
mod lab_capabilities;
pub mod lab_capacity;
mod lab_command;
mod lab_env;
mod lab_offload_provider;
pub(crate) mod lab_plan;
mod lab_selection;
pub use lab_selection::{
    compile_lab_admission_plan, placement_readiness, LabAdmissionPlan, PlacementReadiness,
    PlacementReadinessInvocation, PlacementReadinessPredicate, PlacementReadinessRequest,
    PlacementReadinessState,
};
mod lab_workspace_provenance_provider;
mod lab_workspaces;
mod lab_workspaces_deps;
mod observation_health;
pub use observation_health::RunnerObservationFailure;
mod offload_changed_since;
mod offload_metadata;
mod progress;
pub mod readonly_probe;
mod remote_error;
mod resource_metrics;
mod rig_materialization;
mod runner_cache;
pub mod runner_probe_gate;
mod runner_state_lock;
mod runtime_materialization_status;
mod runtime_overlay_freshness;
mod session;
mod shell_quote;
mod source_materialization;
mod tool_registry;
mod transport;
mod validation_dependencies;
mod validation_dependency_cache;
pub use runner_cache::{
    prune_homeboy_binary_cache, RunnerBinaryCachePruneEntry, RunnerBinaryCachePruneOptions,
    RunnerBinaryCachePruneOutput,
};
pub use runner_probe_gate::{
    invalidate_runner_probes, reset_runner_probe_gate, runner_probe_metrics, RunnerProbeMetrics,
    PROBE_CACHE_TTL_ENV, PROBE_CONCURRENCY_ENV, PROBE_WAIT_ENV,
};
pub use validation_dependencies::RunnerValidationDependencySyncOutput;
pub mod runners;
mod staged_workspace;
pub mod staging_temp;
pub(crate) mod workload;
mod workspace;
pub(crate) use extension_materialization::materialize_lab_job_extension_overlays;
pub(crate) use workspace::copy_snapshot_to_directory;
pub use workspace::register_workspace_snapshot_provider;
#[cfg(test)]
pub(crate) use workspace::verify_lab_workspace_from_env;
pub use workspace::{estimate_cook_materialization, CookMaterializationEstimate};

/// Compute the same controller workspace identity used by Lab snapshot
/// materialization before a detached command is admitted.
pub fn controller_workspace_materialization_identity(
    path: &std::path::Path,
) -> homeboy_core::error::Result<String> {
    workspace::snapshot_identity(path, &[], &[])
}

/// The generic Lab replay contract is an artifact digest, not a mutable
/// controller-workspace observation. Callers which only have the historical
/// `snapshot:` identity must recover through a fresh run.
pub fn generic_lab_replay_artifact_identity(
    path: &std::path::Path,
) -> homeboy_core::error::Result<String> {
    let mut excludes = workspace::default_excludes_for(path);
    for exclude in homeboy_core::source_snapshot::policy_for_path(path).sync_excludes {
        if !excludes.contains(&exclude) {
            excludes.push(exclude);
        }
    }
    workspace::replay_artifact_identity(path, &excludes)
}

pub fn generic_lab_replay_artifact_identity_for_runner(
    runner_id: &str,
    path: &std::path::Path,
) -> homeboy_core::error::Result<String> {
    let runner = load(runner_id)?;
    workspace::replay_artifact_identity(path, &generic_lab_replay_transfer_excludes(&runner, path))
}

pub fn generic_lab_replay_transfer_excludes(
    runner: &Runner,
    path: &std::path::Path,
) -> Vec<String> {
    let mut excludes = workspace::default_excludes_for(path);
    for exclude in runner.policy.snapshot_excludes.iter().chain(
        homeboy_core::source_snapshot::policy_for_path(path)
            .sync_excludes
            .iter(),
    ) {
        if !excludes.contains(exclude) {
            excludes.push(exclude.clone());
        }
    }
    let mut excludes =
        workspace::effective_snapshot_excludes(excludes, &runner.policy.snapshot_includes);
    excludes.sort();
    excludes.dedup();
    excludes
}

pub fn generic_lab_replay_identity_excludes(
    identity: &str,
) -> homeboy_core::error::Result<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(identity).map_err(|_| {
        homeboy_core::error::Error::validation_invalid_argument(
            "generic_lab_command_replay",
            "Lab replay uses a legacy artifact identity that does not persist its transfer exclusion policy",
            None,
            Some(vec!["Reissue the command as a new Lab run to create a policy-bound immutable replay artifact.".to_string()]),
        )
    })?;
    if value["schema"] != "homeboy/lab-replay-artifact/v2"
        || !value["digest"]
            .as_str()
            .is_some_and(|digest| digest.starts_with("sha256:"))
    {
        return Err(homeboy_core::error::Error::validation_invalid_argument(
            "generic_lab_command_replay",
            "Lab replay uses a legacy artifact identity that does not persist its transfer exclusion policy",
            None,
            Some(vec!["Reissue the command as a new Lab run to create a policy-bound immutable replay artifact.".to_string()]),
        ));
    }
    let excludes: Vec<String> =
        serde_json::from_value(value["excludes"].clone()).map_err(|error| {
            homeboy_core::error::Error::internal_json(
                error.to_string(),
                Some("parse replay artifact exclusions".to_string()),
            )
        })?;
    let mut canonical = excludes.clone();
    canonical.sort();
    canonical.dedup();
    if excludes.is_empty()
        || excludes != canonical
        || excludes.iter().any(|exclude| exclude.trim().is_empty())
    {
        return Err(homeboy_core::error::Error::validation_invalid_argument(
            "generic_lab_command_replay",
            "Lab replay artifact has an invalid persisted transfer exclusion policy",
            None,
            Some(vec!["Reissue the command as a new Lab run to create a canonical policy-bound immutable replay artifact.".to_string()]),
        ));
    }
    Ok(excludes)
}
pub(crate) use workspace::update_workspace_resource_lifecycle;
#[cfg(test)]
pub(crate) use workspace::workspace_resource_lifecycle;

pub(crate) use workspace::{
    MaterializedWorkspace, WorkspaceCleanupPolicy, WorkspaceTerminalOutcome,
};

pub use apply::{
    apply_change_artifact, apply_workspace_patch, RunnerWorkspaceApplyOptions,
    RunnerWorkspaceApplyOutput, RunnerWorkspaceApplyStatus,
};
pub use capabilities::{
    evaluate_lab_runner_capabilities_for_inventory, evaluate_lab_runner_capabilities_for_runner,
    prepare_lab_runner_capability, runner_capability_inventory, runner_capability_inventory_until,
    LabRunnerCapabilityContract, LabRunnerGateDecision, LabRunnerGateMode,
    PreparedLabRunnerCapability, RunnerCapabilityInventory, RunnerCapabilityPreflight,
    RunnerRequiredTool, RunnerToolCapabilityRequirement, RunnerToolchainReadinessProbe,
};
pub(crate) use command_path::normalize_runner_command_env_for_homeboy_path;
pub use command_path::preflight_remote_argv_path_translation;
pub(crate) use command_path::set_homeboy_command_selection;
pub use connection::reserve;
pub use connection::{
    close_transport, connect, connect_converging_binary, connect_with_live_lease_adoption,
    diagnostic_status, disconnect, disconnect_local_recovery, ensure_transport,
    peer_session_maintenance, persisted_status, persisted_status_until, persisted_statuses,
    reconcile_status, reconcile_status_with_remote_attestation, reconcile_terminal_jobs,
    remote_lifecycle_plan, status, statuses, statuses_indexed, transport_is_live,
    PeerSessionMaintenanceReport, RunnerReconcileWithAttestationOutcome, TransportFailure,
    TransportLifetime,
};
pub(crate) use connection::{
    configured_runner_homeboy_build_identity, configured_runner_homeboy_handshake_evidence,
    daemon_http_lab_handoff_capabilities, status_for_admission,
};
pub use connection::{
    install_runner_service, repoint_local_runner_service, runner_service_status,
    RunnerServiceReport,
};
pub use connection::{
    observe_service_runner_health, observe_unit_health,
    probe_unit_state as probe_runner_unit_state, register_runner_health_provider,
    runner_unit_health, RunnerUnitHealth, RunnerUnitIncident, RunnerUnitState,
    RunnerUnitTransition,
};
pub use runner_probe_gate::observe_runner_capabilities;
mod upgrade_runners;
pub use availability_provider::register as register_runner_availability_provider;
pub use continuation_provider::register as register_runner_continuation_provider;
pub use daemon_exec_driver::register as register_runner_daemon_exec_driver;
pub use evidence::read_remote_artifact;
pub use evidence::register_runner_evidence_provider;
pub use evidence::runner_artifact_store_token;
pub use evidence::runner_job_log_snapshot_for_session;
pub use evidence::{
    download_remote_artifact, download_remote_artifact_with_intent, is_remote_runner_artifact_path,
    is_reportable_artifact_evidence_path, is_retrievable_runner_artifact,
    mirror_connected_runner_run, mirrored_runner_job_identity, refresh_mirrored_daemon_evidence,
    reportable_artifact_evidence_path, runner_job_live_output, runner_job_log_snapshot,
    RemoteArtifactDownload, RunnerJobLogSnapshot,
};
pub(crate) use execution::exec_with_status_snapshot;
pub use execution::{
    cancel_attached_execs_on_interrupt, canonical_daemon_body, daemon_api_get, daemon_api_post,
    daemon_api_post_json, ensure_runner_extension_parity, exec, exec_request,
    finish_scheduled_terminal_runner_exec_recovery, probe_extension_parity_from_show,
    promote_runner_exec_artifact_dirs_in_store, promote_runner_exec_artifacts_in_store,
    promote_runner_exec_summaries_in_store, promoted_output,
    record_scheduled_terminal_runner_exec_recovery_child_spawn_failure,
    record_scheduled_terminal_runner_exec_recovery_spawn_failure,
    run_scheduled_terminal_runner_exec_recovery, run_scheduled_terminal_runner_exec_recovery_child,
    runner_exec_failure_error, runner_exec_orchestration_provenance,
    runner_exec_structured_summary, runner_job_cancel, runner_job_cancel_for_session,
    runner_job_cancel_projection, schedule_terminal_runner_exec_recovery, ExtensionParityProbe,
    ExtensionShowOutput, RunnerExecDiagnostics, RunnerExecOptions, RunnerExecOutput,
    RunnerExecPromotedOutput, RunnerExecRecoveryChildSchedule, RunnerExecRecoveryDiagnostic,
    RunnerExecRequest, RunnerExecStructuredSummary,
};
pub use execution::{RUNNER_HOSTED_EXEC_ENV, RUNNER_ID_ENV, RUNNER_PLACEMENT_RESOLVED_ENV};
pub(crate) use extension_materialization::extension_source_content_hash;
pub(crate) use extension_materialization::{
    materialize_runner_extension_with_env, materialize_runner_extension_with_exec,
    plan_controller_snapshot_extension, RunnerExtensionMaterializationRequest,
    RunnerExtensionMaterializationSource,
};
pub(crate) use git_dependency_materialization::{
    materialize_git_dependency, RunnerGitDependencyMaterializationOptions,
    RunnerGitDependencyMaterializationOutput,
};
pub use homeboy_refresh::{
    controller_refresh_ref, refresh_homeboy_binary, refresh_live_progress, runner_dev_sync,
    HomeboyBinaryRefreshArtifacts, HomeboyBinaryRefreshFailure, HomeboyBinaryRefreshMode,
    HomeboyBinaryRefreshOptions, HomeboyBinaryRefreshOutput, HomeboyBinaryRefreshPlan,
    HomeboyPathBinarySync, HomeboyRefreshPhase, HomeboyRefreshReadiness,
    HomeboyRefreshReadinessState, RefreshLiveProgress, RunnerDevSyncExtensionProvenance,
    RunnerDevSyncOptions, RunnerDevSyncOutput, RunnerDevSyncPlan,
};
pub use job_preparation::register as register_runner_job_preparation_provider;
pub use lab::offload::{
    hydrate_runner_workspace_dependencies, hydration_failure_error, preaccept_cook_runner,
    LabWorkspaceHydrationStep,
};
pub use lab::secrets::{
    agent_task_runner_provider_secret_env_names,
    preflight_agent_task_runner_provider_secret_env_plan,
};
pub use lab::{
    execute_lab_offload, LabJobOverrides, LabOffloadCommand, LabOffloadOutcome, LabOffloadRequest,
    LabOffloadSourcePathMode, LabOffloadWorkspaceModePolicy, LabRunnerSelectionSource,
};
pub use lab_offload_provider::register as register_runner_lab_offload_provider;
pub use lab_selection::prepare_explicit_lab_runner_for_offload;
pub use lab_staging_controller::enable_production_routing as enable_production_lab_staging;
pub use lab_staging_controller::register as register_lab_staging_controller_driver;
pub use lab_staging_controller::{
    load_lab_staging_recipe, persist_lab_staging_recipe, recorded_lab_hydration_steps,
    LabStagingRecipe, LabStagingRecipeRef, LabStagingRequest,
};
pub use lab_workspace_provenance_provider::register as register_lab_workspace_provenance_provider;
pub use offload_changed_since::{
    lab_offload_changed_since_ref, preflight_lab_offload_changed_since,
    prepare_git_lab_offload_changed_since,
};
pub use offload_metadata::{
    lab_offload_metadata, lab_offload_metadata_with_workspace_mapping,
    lab_offload_metadata_with_workspace_mapping_and_lab_runner_workload,
};
pub use resource_metrics::{
    initialize_job_cgroups, RunnerCgroupMemoryEvidence, RunnerResourceGuardLimits,
    RunnerResourceGuardViolation, RunnerResourceMetrics,
};
pub use runner_staging_store::{
    register_runner_staging_provider, resolve_runner_staging_transport,
};
pub use runtime_materialization_status::{RunnerBinarySource, RuntimeMaterializationStatus};
pub use session::{
    LabRunnerHandoff, RunnerActiveJobError, RunnerActiveJobSource, RunnerActiveJobState,
    RunnerActiveJobsSnapshot, RunnerAdmissionSummary, RunnerArtifactRef, RunnerAvailability,
    RunnerBinaryConvergence, RunnerBinaryConvergenceStatus, RunnerChangedRuntimePath,
    RunnerConnectReport, RunnerDaemonLeaseVerdict, RunnerDaemonVerification,
    RunnerDisconnectReport, RunnerFailureKind, RunnerJob, RunnerLifecycleOwner,
    RunnerMutationArtifacts, RunnerNamedWorkspaceLease, RunnerRecoveryState, RunnerResult,
    RunnerSession, RunnerSessionRole, RunnerSessionState, RunnerStaleDaemonWarning,
    RunnerStaleRuntimePath, RunnerStatusReport, RunnerTunnelMode, RunnerTunnelProcessStartIdentity,
    RunnerVersionSkew, RunnerVersionSkewState, RunnerWorkspaceLease, RunnerWorkspaceLeaseSet,
};
pub use tool_registry::{RunnerToolRegistry, RunnerToolSpec};
pub use transport::RunnerTransport;
pub(crate) use transport::{connected_daemon_session, select_runner_transport, RunnerFileTransfer};
pub use upgrade_runners::register as register_runner_upgrade;
pub use workspace::{
    classify_workspace, hydrate_prepared_workspace_source_snapshot, lab_host_runner_id,
    lab_host_workspace_roots, list_workspaces, plan_workspace_pull, prune_workspaces,
    pull_workspace, record_lab_workspace, resolve_workspace_ref, sync_workspace, update_workspace,
    verify_workspace_ref_hydration_source, workspace_snapshots, ByteFileCounts,
    RunnerWorkspaceClassification, RunnerWorkspaceCurrentSummary, RunnerWorkspaceListEntry,
    RunnerWorkspaceListOutput, RunnerWorkspaceMaterializationContract,
    RunnerWorkspaceMaterializationPlan, RunnerWorkspaceOutputPaths, RunnerWorkspacePruneEntry,
    RunnerWorkspacePruneOptions, RunnerWorkspacePruneOutput, RunnerWorkspacePruneSkippedEntry,
    RunnerWorkspacePullOptions, RunnerWorkspacePullOutput, RunnerWorkspacePullPlan,
    RunnerWorkspaceRefResolution, RunnerWorkspaceSnapshotAppliedFilters,
    RunnerWorkspaceSnapshotEntry, RunnerWorkspaceSnapshotFilters, RunnerWorkspaceSnapshotsOutput,
    RunnerWorkspaceSyncMode, RunnerWorkspaceSyncOptions, RunnerWorkspaceSyncOutput,
    RunnerWorkspaceUpdateOptions, RunnerWorkspaceUpdateOutput, WorkspaceContentManifest,
    WorkspaceContentManifestEntry, WorkspaceControl,
};
pub use workspace::{
    materialization_commit, materialization_plan, prune_workspace_blobs, reap_run_workspace,
};
#[cfg(test)]
pub(crate) use workspace::{workspace_content_hash, workspace_content_manifest_for_policy};
pub(crate) use workspace::{
    workspace_content_hash_algorithm, WORKSPACE_CONTENT_DEFAULT_PERMISSION_POLICY,
};

use homeboy_runner_contract::RunnerKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Runner {
    #[serde(skip_deserializing, default)]
    pub id: String,
    pub kind: RunnerKind,
    #[serde(default)]
    pub server_id: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<String>,
    #[serde(flatten)]
    pub settings: RunnerSettings,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub secret_env: HashMap<String, RunnerSecretEnvRef>,
    #[serde(default)]
    pub resources: HashMap<String, Value>,
    #[serde(default, skip_serializing_if = "RunnerPolicy::is_empty")]
    pub policy: RunnerPolicy,
}

impl Runner {
    /// Names explicitly marked secret by this runner's configuration, without
    /// resolving any reference or reading the runner host's environment.
    pub fn configured_secret_env_names(&self) -> std::collections::HashSet<&str> {
        self.secret_env
            .keys()
            .map(String::as_str)
            .chain(execution::declared_runtime_provider_secret_env(&self.env))
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunnerSpec {
    pub workspace_root: Option<String>,
    pub kind: RunnerKind,
    pub settings: RunnerSettings,
    pub env: HashMap<String, String>,
    pub resources: HashMap<String, Value>,
    pub security: server::RunnerSecurityConfig,
}

/// A value-free migration plan for legacy credential-shaped runner env entries.
/// It is safe to show in diagnostics and records the durable secret reference
/// that an apply operation will create.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerSecretEnvMigrationPlan {
    pub runner_id: String,
    pub entries: Vec<RunnerSecretEnvMigrationEntry>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerSecretEnvMigrationEntry {
    pub key: String,
    pub location: String,
    pub secret: String,
}

impl RunnerSecretEnvMigrationPlan {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl RunnerSpec {
    pub fn from_runner(runner: &Runner) -> Self {
        Self {
            workspace_root: runner.workspace_root.clone(),
            kind: runner.kind.clone(),
            settings: runner.settings.clone(),
            env: runner.env.clone(),
            resources: runner.resources.clone(),
            security: server::RunnerSecurityConfig {
                secret_env: runner.secret_env.clone(),
                policy: runner.policy.clone(),
            },
        }
    }

    pub fn into_runner(self, id: String, kind: RunnerKind, server_id: Option<String>) -> Runner {
        Runner {
            id,
            kind,
            server_id,
            workspace_root: self.workspace_root,
            settings: self.settings,
            env: self.env,
            secret_env: self.security.secret_env,
            resources: self.resources,
            policy: self.security.policy,
        }
    }

    pub fn into_server_runner(self) -> ServerRunner {
        ServerRunner {
            workspace_root: self.workspace_root,
            settings: self.settings,
            env: self.env,
            resources: self.resources,
            security: self.security,
        }
    }

    pub fn effective_env(&self) -> HashMap<String, String> {
        self.normalized_env().0
    }

    /// Runner-wide baseline and its contributing layers, in precedence order
    /// for each key. This does not resolve references or inspect a live job.
    pub fn effective_env_with_sources(&self) -> HashMap<String, (String, Vec<&'static str>)> {
        let (env, normalization) = self.normalized_env();
        env.into_iter()
            .map(|(key, value)| {
                let mut sources = Vec::new();
                if self.env.contains_key(&key) {
                    sources.push("runner.env");
                }
                match key.as_str() {
                    "PATH" => {
                        if normalization.local_tool_path {
                            sources.push("local_tool_path");
                        }
                        if normalization.homeboy_path_prefix {
                            sources.push("runner.homeboy_path");
                        }
                    }
                    "HOMEBOY_COMMAND" if normalization.homeboy_command_default => {
                        sources.push("runner.homeboy_path");
                    }
                    _ => {}
                }
                (key, (value, sources))
            })
            .collect()
    }

    fn normalized_env(
        &self,
    ) -> (
        HashMap<String, String>,
        command_path::RunnerPathNormalization,
    ) {
        let mut env = self.env.clone();
        let normalization = if self.kind == RunnerKind::Local {
            normalize_runner_command_env_for_homeboy_path(
                &mut env,
                self.settings.homeboy_path.as_deref(),
            )
        } else {
            // A non-local runner executes on its own host. A controller-derived
            // `PATH` would leak controller-home entries into every remote job
            // and accumulate a `_homeboy_binaries` slot per refresh (#15158).
            // The runner computes `PATH` from its own environment at dispatch
            // time, so only the control-binary selection is effective here.
            command_path::RunnerPathNormalization {
                homeboy_command_default: set_homeboy_command_selection(
                    &mut env,
                    self.settings.homeboy_path.as_deref(),
                ),
                ..Default::default()
            }
        };
        (env, normalization)
    }
}

impl From<ServerRunner> for RunnerSpec {
    fn from(runner: ServerRunner) -> Self {
        Self {
            workspace_root: runner.workspace_root,
            // Server-embedded runners are SSH capabilities (`runner_from_spec`
            // materializes them as `RunnerKind::Ssh`), so their effective env
            // must never synthesize a controller PATH.
            kind: RunnerKind::Ssh,
            settings: runner.settings,
            env: runner.env,
            resources: runner.resources,
            security: runner.security,
        }
    }
}

pub(crate) fn remote_runner_homeboy_path<'a>(runner: &'a Runner, context: &str) -> Result<&'a str> {
    match runner.kind {
        RunnerKind::Local => Ok(runner.settings.homeboy_path.as_deref().unwrap_or("homeboy")),
        RunnerKind::Ssh => runner
            .settings
            .homeboy_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| missing_remote_homeboy_path_error(runner, context)),
    }
}

pub fn runner_homeboy_path_for_command(id: &str, context: &str) -> Result<String> {
    let runner = load(id)?;
    remote_runner_homeboy_path(&runner, context).map(str::to_string)
}

fn missing_remote_homeboy_path_error(runner: &Runner, context: &str) -> Error {
    Error::validation_invalid_argument(
        "homeboy_path",
        format!(
            "{context} requires runner `{}` to configure runner.homeboy_path; refusing to use bare `homeboy` on a remote runner because PATH may select a stale binary",
            runner.id
        ),
        Some(runner.id.clone()),
        Some(vec![
            format!(
                "Configure an explicit remote Homeboy binary path for runner `{}` with `homeboy runner merge {}` or `homeboy runner refresh-homeboy {}`.",
                runner.id, runner.id, runner.id
            ),
            "Use an absolute path to the runner-side Homeboy binary, then reconnect the runner daemon.".to_string(),
        ]),
    )
}

impl ConfigEntity for Runner {
    const ENTITY_TYPE: &'static str = "runner";
    const DIR_NAME: &'static str = "runners";
    const REPLACEABLE_MAPS: &'static [&'static str] = &["env"];

    fn id(&self) -> &str {
        &self.id
    }

    fn set_id(&mut self, id: String) {
        self.id = id;
    }

    fn not_found_error(id: String, suggestions: Vec<String>) -> Error {
        Error::runner_not_found(id, suggestions)
    }

    /// The backing server is loaded from the *same* root the runner is being
    /// written to. Loading it from the process root would accept an SSH runner
    /// into one installation on the strength of a server that only exists in
    /// another.
    fn validate_in_root(&self, config_root: &std::path::Path) -> Result<()> {
        if matches!(self.kind, RunnerKind::Ssh) {
            let server_id = self.server_id.as_deref().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "server_id",
                    "SSH runners require server_id",
                    None,
                    None,
                )
            })?;
            server::load_in_root(config_root, server_id)?;
        }

        server::validate_runner_settings(&self.settings, "concurrency_limit", None)?;
        server::validate_runner_env(&self.env, "env")?;

        Ok(())
    }

    fn dependents_in_root(_config_root: &std::path::Path, _id: &str) -> Result<Vec<String>> {
        Ok(vec![])
    }
}

/// Register `Runner` as a config entity so it participates in config-id/alias
/// collision detection. Called once at startup, mirroring how feature crates
/// (e.g. the tunnel crate) register their own entities; when the runner crate
/// is extracted this call moves into that crate's startup registration.
pub fn register_runner_config_entity() {
    config::register_config_entity::<Runner>();
}

pub fn load(id: &str) -> Result<Runner> {
    load_in_roots(&homeboy_core::paths::PathRoots::from_environment()?, id)
}

pub fn load_in_roots(roots: &homeboy_core::paths::PathRoots, id: &str) -> Result<Runner> {
    if id == "local" {
        return Ok(builtin_local_runner());
    }

    if let Ok(runner) = config::load_in_root::<Runner>(roots.config(), id) {
        if runner.kind == RunnerKind::Local {
            return Ok(runner);
        }
    }

    if let Ok(runner) = load_server_runner_in_root(roots.config(), id) {
        return Ok(runner);
    }

    if let Some(runner_id) = resolve_reserved_runner_alias(id)? {
        if runner_id == host_runner::ID {
            return load_in_roots(roots, &runner_id);
        }
        return load_server_runner_in_root(roots.config(), &runner_id);
    }

    if id == host_runner::ID {
        if let Some(runner) = host_runner::runner() {
            return Ok(runner);
        }
    }

    if let Some(runner) = execution_context_runner(id) {
        return Ok(runner);
    }

    if let Some(runner) = workspace::lab_host_runner_in_roots(roots, id) {
        return Ok(runner);
    }

    Err(Error::runner_not_found(
        id.to_string(),
        runner_suggestions(id),
    ))
}

fn resolve_reserved_runner_alias(id: &str) -> Result<Option<String>> {
    if !id.eq_ignore_ascii_case("lab") {
        return Ok(None);
    }

    let lab_runner_ids = configured_lab_runner_ids()?;
    if lab_runner_ids.is_empty() {
        return Ok(None);
    }

    if let Some(runner_id) = resolve_default_lab_runner()? {
        return Ok(Some(runner_id));
    }

    if let Some(preferred) = defaults::load_config().lab.preferred_runner {
        if lab_runner_ids
            .iter()
            .any(|runner_id| runner_id == &preferred)
        {
            return Ok(Some(preferred));
        }
    }

    if lab_runner_ids.len() == 1 {
        return Ok(Some(lab_runner_ids[0].clone()));
    }

    Err(Error::runner_not_found(id.to_string(), lab_runner_ids))
}

/// Configured Lab runners whose recorded daemon is skewed from this
/// controller, with the shared skew verdict. Reads persisted sessions only, so
/// a refusal can name the skew without another admission probe.
pub fn configured_lab_runner_version_skews() -> Vec<(String, RunnerVersionSkew)> {
    configured_lab_runner_ids()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|runner_id| {
            let skew = persisted_status(&runner_id).ok()?.version_skew()?;
            skew.is_skewed().then_some((runner_id, skew))
        })
        .collect()
}

fn configured_lab_runner_ids() -> Result<Vec<String>> {
    let mut ids: Vec<String> = lab_runners()?.into_iter().map(|runner| runner.id).collect();
    ids.sort();
    Ok(ids)
}

fn runner_suggestions(id: &str) -> Vec<String> {
    list()
        .map(|runners| {
            let id_lower = id.to_lowercase();
            let mut matches: Vec<String> = runners
                .into_iter()
                .filter_map(|runner| {
                    let runner_id_lower = runner.id.to_lowercase();
                    (runner_id_lower.starts_with(&id_lower)
                        || runner_id_lower.ends_with(&id_lower)
                        || runner_id_lower.contains(&format!("-{id_lower}"))
                        || (id_lower.starts_with("lab") && runner_id_lower.contains("lab")))
                    .then_some(runner.id)
                })
                .collect();
            matches.sort();
            matches.dedup();
            matches.truncate(3);
            matches
        })
        .unwrap_or_default()
}

fn builtin_local_runner() -> Runner {
    Runner {
        id: "local".to_string(),
        kind: RunnerKind::Local,
        server_id: None,
        workspace_root: std::env::current_dir()
            .ok()
            .map(|path| path.display().to_string()),
        settings: server::RunnerSettings::default(),
        env: HashMap::new(),
        secret_env: HashMap::new(),
        resources: HashMap::new(),
        policy: server::RunnerPolicy::default(),
    }
}

/// Materialize the current Lab execution host as a local runner only when a
/// nested command asks for the runner that selected this process. The configured
/// registry always wins, so controller-side and ordinary local lookup retain
/// their existing behavior.
fn execution_context_runner(id: &str) -> Option<Runner> {
    let runner_id = homeboy_core::resource_policy_context::lab_execution_runner_id()?;
    (runner_id == id).then(|| Runner {
        id: runner_id,
        ..builtin_local_runner()
    })
}

pub fn effective_env(id: &str) -> Result<HashMap<String, String>> {
    let runner = load(id)?;
    Ok(RunnerSpec::from_runner(&runner).effective_env())
}

pub fn list() -> Result<Vec<Runner>> {
    let mut runners: Vec<Runner> = vec![builtin_local_runner()];
    runners.extend(
        config::list::<Runner>()?
            .into_iter()
            .filter(|runner| runner.kind == RunnerKind::Local)
            .filter(|runner| runner.id != "local"),
    );
    runners.extend(list_configured_lab_runners()?);
    if let Some(runner) = homeboy_core::resource_policy_context::lab_execution_runner_id()
        .and_then(|runner_id| execution_context_runner(&runner_id))
        .filter(|runner| !runners.iter().any(|configured| configured.id == runner.id))
    {
        runners.push(runner);
    }
    if let Some(runner) = host_runner::runner()
        .filter(|runner| !runners.iter().any(|configured| configured.id == runner.id))
    {
        runners.push(runner);
    }
    runners.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(runners)
}

/// Lab runners backed by the server registry, excluding built-in and
/// execution-context aliases and the controller's own daemon.
pub fn list_configured_lab_runners() -> Result<Vec<Runner>> {
    let mut runners: Vec<_> = server::list()?
        .into_iter()
        .filter_map(|server| {
            server
                .runner
                .map(|runner| runner_from_server(&server.id, runner))
        })
        .collect();
    runners.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(runners)
}

/// Whether `runner_id` names this host's own daemon, synthesized from its
/// live lease. It is `Local` in kind but admits through daemon transport.
pub fn is_host_daemon_runner(runner_id: &str) -> bool {
    runner_id == host_runner::ID
}

/// Runners eligible for Lab placement. Configured SSH runners keep priority;
/// a co-located controller falls back to this host's own daemon.
fn lab_runners() -> Result<Vec<Runner>> {
    let runners = list()?;
    let ssh: Vec<Runner> = runners
        .iter()
        .filter(|runner| runner.kind == RunnerKind::Ssh)
        .cloned()
        .collect();
    if !ssh.is_empty() {
        return Ok(ssh);
    }
    Ok(runners.into_iter().filter(host_runner::is_host).collect())
}

pub fn resolve_default_lab_runner() -> Result<Option<String>> {
    Ok(lab_runner_readiness()?.selected_runner_id)
}

/// The Lab runner work should wait for when none is ready now: the preferred
/// runner when one is configured, otherwise the only configured Lab runner.
/// Readiness is not consulted; this names a runner, it does not admit one.
pub fn lab_runner_wait_target() -> Result<Option<String>> {
    let runners: Vec<String> = lab_runners()?.into_iter().map(|runner| runner.id).collect();
    Ok(lab_runner_wait_target_from(
        defaults::load_config().lab.preferred_runner.as_deref(),
        runners,
    ))
}

fn lab_runner_wait_target_from(preferred: Option<&str>, runners: Vec<String>) -> Option<String> {
    if let Some(preferred) = preferred.filter(|preferred| runners.iter().any(|id| id == preferred))
    {
        return Some(preferred.to_string());
    }
    match runners.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// A generic, live inventory of Lab-capable runners. Consumers use this rather
/// than reducing runner state to an optional default ID, which loses the reason
/// a connected runner was not selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabRunnerReadiness {
    pub state: LabRunnerReadinessState,
    pub selected_runner_id: Option<String>,
    pub available_runner_ids: Vec<String>,
    pub reasons: Vec<String>,
    pub remediation_commands: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabRunnerReadinessState {
    Absent,
    ConnectedReady,
    ConnectedIneligible,
    Stale,
    CapacityBlocked,
    Disconnected,
    /// A connected runner whose readiness evidence is missing, stale, or
    /// failed transiently (`daemon_freshness_unavailable`, a timed-out status
    /// probe, no observation yet). Admission waits and re-observes.
    ReadinessUnobserved,
}

/// Reasons that name missing readiness evidence on a connected runner rather
/// than a proven refusal. A runner refused only for these is
/// [`LabRunnerReadinessState::ReadinessUnobserved`].
const TRANSIENT_READINESS_REASONS: &[&str] = &[
    "daemon_freshness_unavailable",
    "daemon_unverified",
    "active_jobs_unavailable",
];

// A detached admission retry must not turn an operator command into an
// unbounded sweep across every configured remote runner.
const DETACHED_QUEUE_REFRESH_LIMIT: usize = 3;

impl LabRunnerReadinessState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::ConnectedReady => "connected_ready",
            Self::ConnectedIneligible => "connected_ineligible",
            Self::Stale => "stale",
            Self::CapacityBlocked => "capacity_blocked",
            Self::Disconnected => "disconnected",
            Self::ReadinessUnobserved => "readiness_unobserved",
        }
    }
}

pub fn lab_runner_readiness() -> Result<LabRunnerReadiness> {
    let preferred = defaults::load_config().lab.preferred_runner;
    let candidates: Vec<_> = lab_runners()?
        .into_iter()
        .filter_map(|runner| {
            let status = status(&runner.id).ok()?;
            let policy = RunnerAdmissionPolicy::configured(Some(&runner), &status, None);
            Some(lab_runner_admission_candidate(&runner.id, &status, &policy))
        })
        .collect();
    Ok(lab_runner_readiness_from_candidates(
        preferred.as_deref(),
        candidates,
    ))
}

/// Admit one connected runner for a bounded readiness repair without treating
/// its missing capability as workload readiness. Transport freshness, idle
/// ownership, and active-job evidence remain mandatory.
pub fn runner_readiness_repair_admitted(runner_id: &str) -> Result<bool> {
    let runner = load(runner_id)?;
    let status = status(runner_id)?;
    let candidate = lab_runner_admission_candidate(
        runner_id,
        &status,
        &RunnerAdmissionPolicy {
            capacity: runner.settings.concurrency_limit,
            capabilities_ready: false,
            exact_version: lab::offload::metadata::require_exact_runner_version(&runner.settings),
        },
    );
    Ok(candidate.connected
        && !candidate.stale_daemon
        && candidate.admission_fresh
        && candidate.active_jobs_available
        && candidate.is_idle())
}

/// Refresh a bounded set of connected-runner admission observations before a
/// hot controller rejects a portable workload. This is read-only: it neither
/// reconnects sessions nor settles jobs, so it is a targeted alternative to a
/// full runner doctor while still exposing the current admission predicate.
pub fn refresh_lab_runner_readiness_for_admission() -> Result<LabRunnerReadiness> {
    let preferred = defaults::load_config().lab.preferred_runner;
    let mut runner_ids = configured_lab_runner_ids()?;
    runner_ids.sort_by_key(|runner_id| {
        (
            Some(runner_id.as_str()) != preferred.as_deref(),
            runner_id.clone(),
        )
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut observations = Vec::new();
    for runner_id in runner_ids.into_iter().take(DETACHED_QUEUE_REFRESH_LIMIT) {
        observations.push(retry_admission_candidate(&runner_id, deadline));
    }
    lab_runner_readiness_from_refresh_observations(preferred.as_deref(), observations)
}

/// Read one explicitly selected runner for immediate workload admission. Unlike
/// the bounded inventory refresh, this never substitutes another runner.
pub fn lab_runner_readiness_for_admission(runner_id: &str) -> Result<LabRunnerReadiness> {
    match retry_admission_candidate(
        runner_id,
        std::time::Instant::now() + std::time::Duration::from_secs(20),
    ) {
        Ok(candidate) => Ok(lab_runner_readiness_from_candidates(
            Some(runner_id),
            vec![candidate],
        )),
        // A timed-out or transport-lost probe is unobserved readiness, not a
        // refusal; the shared classifier refuses every other failure.
        Err(error) => {
            lab_runner_readiness_from_refresh_observations(Some(runner_id), vec![Err(error)])
        }
    }
}

fn retry_admission_candidate(
    runner_id: &str,
    deadline: std::time::Instant,
) -> Result<DefaultLabRunnerCandidate> {
    let mut result = Err(Error::internal_unexpected("runner probe not attempted"));
    for attempt in 0..3 {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        result = observe_lab_runner_admission_candidate(
            runner_id,
            deadline.min(now + std::time::Duration::from_secs(5)),
        );
        if result
            .as_ref()
            .is_ok_and(|candidate| candidate.connected && !candidate.unverified_daemon)
        {
            return result;
        }
        if attempt < 2 {
            std::thread::sleep(
                std::time::Duration::from_millis(250 << attempt)
                    .min(deadline.saturating_duration_since(std::time::Instant::now())),
            );
        }
    }
    result.map_err(|error| {
        let message =
            format!("blocked_runner_unavailable: {error}; run homeboy runner connect {runner_id}");
        // Keep the probe's typed code so admission can tell a lost
        // transport from a definitive refusal.
        let mut blocker = Error::new(error.code, message, serde_json::Value::Null);
        blocker.details = serde_json::json!({
            "classification": "blocked_runner_unavailable",
            "runner": runner_id,
            "recovery_command": format!("homeboy runner connect {runner_id}"),
        });
        blocker
    })
}

fn observe_lab_runner_admission_candidate(
    runner_id: &str,
    deadline: std::time::Instant,
) -> Result<DefaultLabRunnerCandidate> {
    let runner = load(runner_id)?;
    runner_probe_gate::invalidate_runner_probes(runner_id);
    let status = runner_admission_snapshot(
        runner_id,
        Some(deadline),
        RunnerAdmissionReadiness::Observation,
    )?
    .status;
    // A capability probe failure is an observation failure here, not a
    // readiness verdict: readiness refresh reports it as unobserved.
    let capabilities_ready = status.configured_job_binary_build_identity.is_some()
        || !runner_capability_inventory_until(runner_id, deadline)?
            .runtime_ids
            .is_empty();
    Ok(lab_runner_admission_candidate(
        runner_id,
        &status,
        &RunnerAdmissionPolicy {
            capacity: runner.settings.concurrency_limit,
            capabilities_ready,
            exact_version: lab::offload::metadata::require_exact_runner_version(&runner.settings),
        },
    ))
}

fn lab_runner_admission_candidate(
    runner_id: &str,
    status: &RunnerStatusReport,
    policy: &RunnerAdmissionPolicy,
) -> DefaultLabRunnerCandidate {
    let RunnerAdmissionPolicy {
        capacity,
        capabilities_ready,
        exact_version,
    } = *policy;
    let lease_verdict = status.daemon_lease_verdict(None);
    // A freshness observation without a published lease identity cannot
    // prove that the observed daemon is the session's current daemon. Keep
    // it unverified (not stale); `admission_fresh` still fences all work until
    // the lease is published and matched.
    let unverified_daemon = !lease_verdict.lease_published;

    let controller = crate::controller_identity::compatibility_controller_identity();
    let controller_warning = status.session.as_ref().and_then(|session| {
        (exact_version && lab::offload::metadata::lab_runner_homeboy_version_drift(status)).then(
            || {
                RunnerStaleDaemonWarning::new(
                    runner_id,
                    session.homeboy_version.clone(),
                    controller.version,
                    session.homeboy_build_identity.clone(),
                    Some(controller.display),
                )
            },
        )
    });
    let skew = status.version_skew();
    let controller_behind = skew.as_ref().filter(|skew| {
        matches!(skew.state, RunnerVersionSkewState::ControllerBehind)
            && (controller_warning.is_some()
                || skew.compatibility == session::RunnerVersionSkewCompatibility::LabContract)
    });
    let admission_warning = controller_warning
        .as_ref()
        .or_else(|| status.admission_blocking_stale_daemon());
    DefaultLabRunnerCandidate {
        id: runner_id.to_string(),
        connected: status.connected,
        capacity,
        stale_daemon: admission_warning.is_some(),
        unverified_daemon,
        freshness_observation_unavailable: status
            .daemon_freshness
            .as_ref()
            .is_none_or(|freshness| freshness.is_observation_unavailable()),
        admission_fresh: lab::offload::metadata::lab_runner_admission_refusal(
            status,
            exact_version,
        )
        .is_none(),
        admission_failure_reason: if let Some(reason) =
            controller_behind.and_then(|skew| skew.explanation(runner_id))
        {
            Some(format!(
                "{}: {reason}",
                homeboy_core::substrate_wait::CONTROLLER_BEHIND
            ))
        } else if status.under_pressure() {
            Some("pressure".to_string())
        } else {
            admission_warning
                .map(|warning| format!("{}: {}", warning.mismatch_predicate, warning.message))
        },
        // Exact-build drift the runner refresh cannot converge (the
        // controller is behind, or on another build of the runner's release)
        // takes the shared skew verdict's controller-side action.
        admission_remediation: controller_behind
            .or_else(|| controller_warning.as_ref().and(skew.as_ref()))
            .filter(|skew| skew.is_skewed() && skew.runner_refresh_ref().is_none())
            .and_then(|skew| skew.next_action(runner_id))
            .or_else(|| {
                admission_warning.map(|warning| warning.safe_recovery_commands().join(" && "))
            }),
        active_jobs: status.capacity_held_job_count(),
        queued_jobs: status.queued_job_count(),
        active_jobs_available: status.active_job_state == RunnerActiveJobState::Available,
        capabilities_ready,
    }
}

fn lab_runner_readiness_from_refresh_observations(
    preferred: Option<&str>,
    observations: Vec<Result<DefaultLabRunnerCandidate>>,
) -> Result<LabRunnerReadiness> {
    let mut candidates = Vec::new();
    let mut failures = Vec::new();
    for observation in observations {
        match observation {
            Ok(candidate) => candidates.push(candidate),
            Err(error) => failures.push(serde_json::json!({
                "code": error.code.as_str(),
                "message": error.message,
                "details": error.details,
            })),
        }
    }
    let observed_candidate = !candidates.is_empty();
    let readiness = lab_runner_readiness_from_candidates(preferred, candidates);
    if observed_candidate || failures.is_empty() {
        return Ok(readiness);
    }
    // Every status probe timed out or lost its transport, for example while
    // the runner daemon restarts: readiness is unobserved, so admission waits
    // and re-observes (bounded by consecutive failed observations) instead of
    // failing the work on missing evidence.
    use homeboy_core::error::ErrorCode;
    let codes = failures
        .iter()
        .map(|failure| failure.get("code").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>();
    let timeout = ErrorCode::RemoteCommandTimeout.as_str();
    let transport = ErrorCode::RunnerLabTransportFailure.as_str();
    let reason = if codes.iter().all(|code| *code == Some(timeout)) {
        Some("status_probe_timeout")
    } else if codes
        .iter()
        .all(|code| *code == Some(timeout) || *code == Some(transport))
    {
        Some("status_probe_transport_failure")
    } else {
        None
    };
    if let Some(reason) = reason {
        return Ok(LabRunnerReadiness {
            state: LabRunnerReadinessState::ReadinessUnobserved,
            selected_runner_id: preferred.map(str::to_string),
            available_runner_ids: Vec::new(),
            reasons: vec![reason.to_string()],
            remediation_commands: vec![preferred.map_or_else(
                || "homeboy runner status --full".to_string(),
                |runner_id| format!("homeboy runner status {runner_id}"),
            )],
        });
    }
    Err(homeboy_core::error::Error::new(
        ErrorCode::RunnerLabTransportFailure,
        "No Lab runner completed the bounded admission refresh",
        serde_json::json!({
            "runner_failures": failures,
            "observed_readiness_state": readiness.state.as_str(),
            "available_runner_ids": readiness.available_runner_ids,
        }),
    ))
}

fn lab_runner_readiness_from_candidates(
    preferred: Option<&str>,
    candidates: Vec<DefaultLabRunnerCandidate>,
) -> LabRunnerReadiness {
    let availability: Vec<_> = candidates
        .iter()
        .map(DefaultLabRunnerCandidate::availability)
        .collect();
    let available_runner_ids: Vec<_> = availability
        .iter()
        .filter(|runner| runner.accepts_jobs)
        .map(|runner| runner.runner_id.clone())
        .collect();
    // A ready snapshot must select from the same observed availability it
    // reports. Default discovery also permits disconnected SSH targets, but
    // those must not displace an already admitted connected runner here.
    let selected_runner_id = if available_runner_ids.is_empty() {
        resolve_default_lab_runner_from_candidates(preferred, candidates.clone())
    } else {
        resolve_default_lab_runner_from_candidates(
            preferred,
            candidates
                .iter()
                .filter(|candidate| available_runner_ids.contains(&candidate.id))
                .cloned(),
        )
        .or_else(|| available_runner_ids.iter().min().cloned())
    };
    let reasons: Vec<_> = availability
        .iter()
        .flat_map(|runner| runner.reasons.iter().cloned())
        .collect();
    let state = if candidates.is_empty() {
        LabRunnerReadinessState::Absent
    } else if !available_runner_ids.is_empty() {
        LabRunnerReadinessState::ConnectedReady
    } else if candidates.iter().any(|candidate| candidate.connected)
        && candidates
            .iter()
            .filter(|candidate| candidate.connected)
            .all(DefaultLabRunnerCandidate::readiness_unobserved)
    {
        LabRunnerReadinessState::ReadinessUnobserved
    } else if candidates
        .iter()
        .any(DefaultLabRunnerCandidate::has_stale_daemon)
    {
        LabRunnerReadinessState::Stale
    } else if reasons
        .iter()
        .any(|reason| matches!(reason.as_str(), "capacity_reached" | "pressure"))
    {
        LabRunnerReadinessState::CapacityBlocked
    } else if candidates.iter().any(|candidate| candidate.connected) {
        LabRunnerReadinessState::ConnectedIneligible
    } else {
        LabRunnerReadinessState::Disconnected
    };
    let remediation_commands = match state {
        LabRunnerReadinessState::Absent => vec!["homeboy runner connect <runner-id>".to_string()],
        LabRunnerReadinessState::ConnectedReady => Vec::new(),
        LabRunnerReadinessState::ConnectedIneligible | LabRunnerReadinessState::CapacityBlocked => {
            candidates
                .iter()
                .map(|candidate| {
                    if !candidate.connected
                        || (!candidate.admission_fresh
                            && !candidate.freshness_observation_unavailable)
                    {
                        format!("homeboy runner connect {}", candidate.id)
                    } else {
                        format!("homeboy runner status {}", candidate.id)
                    }
                })
                .collect()
        }
        LabRunnerReadinessState::Stale => candidates
            .iter()
            .filter(|candidate| candidate.has_stale_daemon())
            .map(|candidate| {
                candidate.admission_remediation.clone().unwrap_or_else(|| {
                    if !candidate.admission_fresh && !candidate.freshness_observation_unavailable {
                        format!("homeboy runner connect {}", candidate.id)
                    } else {
                        format!("homeboy runner doctor {} --scope lab-offload", candidate.id)
                    }
                })
            })
            .collect(),
        LabRunnerReadinessState::Disconnected => candidates
            .iter()
            .map(|candidate| format!("homeboy runner connect {}", candidate.id))
            .collect(),
        LabRunnerReadinessState::ReadinessUnobserved => candidates
            .iter()
            .filter(|candidate| candidate.connected)
            .map(|candidate| format!("homeboy runner status {}", candidate.id))
            .collect(),
    };
    LabRunnerReadiness {
        state,
        selected_runner_id,
        available_runner_ids,
        reasons,
        remediation_commands,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DefaultLabRunnerCandidate {
    id: String,
    connected: bool,
    capacity: Option<usize>,
    /// A *proven* compatibility mismatch, or a probe that failed on a runner
    /// that has one. Hard-fences selection.
    stale_daemon: bool,
    /// The daemon freshness/lease identity is not attributable to a current
    /// generation. It is not proof of staleness, but missing lease identity
    /// still fails closed through `admission_fresh`.
    unverified_daemon: bool,
    /// An absent or incomplete freshness probe is not a completed lease check.
    freshness_observation_unavailable: bool,
    admission_fresh: bool,
    admission_failure_reason: Option<String>,
    admission_remediation: Option<String>,
    /// Slots held toward `capacity`: running jobs only (#19863).
    active_jobs: usize,
    /// Live jobs still queued for a slot. They do not hold capacity, but a
    /// runner with queued work is not idle.
    queued_jobs: usize,
    active_jobs_available: bool,
    capabilities_ready: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DefaultLabRunnerReadiness {
    eligible: bool,
    score: i32,
}

/// How far an unverified runner ranks below an otherwise identical verified
/// one. Large enough that any verified candidate wins, small enough that the
/// score stays positive so the runner remains eligible.
const UNVERIFIED_DAEMON_SELECTION_PENALTY: i32 = 50;

impl DefaultLabRunnerCandidate {
    /// No running job holds a slot and none is queued for one.
    fn is_idle(&self) -> bool {
        self.active_jobs == 0 && self.queued_jobs == 0
    }

    fn has_stale_daemon(&self) -> bool {
        self.stale_daemon
            || (!self.admission_fresh
                && !self.unverified_daemon
                && !self.freshness_observation_unavailable)
    }

    fn availability(&self) -> RunnerAvailability {
        let mut availability = RunnerAvailability::from_status_parts(
            self.id.clone(),
            self.connected,
            self.stale_daemon,
            self.active_jobs,
            if self.active_jobs_available {
                &RunnerActiveJobState::Available
            } else {
                &RunnerActiveJobState::Unavailable
            },
            self.capacity,
        );
        if !self.admission_fresh && !self.stale_daemon {
            availability
                .reasons
                .push("daemon_freshness_unavailable".to_string());
            availability.accepts_jobs = false;
        }
        if let Some(reason) = &self.admission_failure_reason {
            // A verified version blocker is more actionable than the generic
            // stale-daemon label and must bind the scheduler's wait.
            if homeboy_core::substrate_wait::controller_behind_wait(reason).is_some() {
                availability.reasons.insert(0, reason.clone());
            } else {
                availability.reasons.push(reason.clone());
            }
            availability.accepts_jobs = false;
        }
        if !self.active_jobs_available
            && !availability
                .reasons
                .iter()
                .any(|reason| reason == "active_jobs_unavailable")
        {
            availability
                .reasons
                .push("active_jobs_unavailable".to_string());
            availability.accepts_jobs = false;
        }
        if !self.capabilities_ready {
            availability
                .reasons
                .push("required_capabilities_unavailable".to_string());
            availability.accepts_jobs = false;
        }
        // Name missing evidence separately from proven stale state. Admission
        // still stays closed above whenever freshness/lease proof is absent.
        if self.unverified_daemon {
            availability.reasons.push("daemon_unverified".to_string());
        }
        availability
    }

    /// Connected, with no proven refusal: only readiness evidence is
    /// missing. A known repair (`admission_remediation`) is a proven state.
    fn readiness_unobserved(&self) -> bool {
        let availability = self.availability();
        self.connected
            && !self.stale_daemon
            && self.admission_remediation.is_none()
            && (self.admission_fresh || self.freshness_observation_unavailable)
            && !availability.accepts_jobs
            && !availability.reasons.is_empty()
            && availability
                .reasons
                .iter()
                .all(|reason| TRANSIENT_READINESS_REASONS.contains(&reason.as_str()))
    }

    fn readiness(&self) -> DefaultLabRunnerReadiness {
        // Eligibility for *default* selection is looser than
        // `availability().accepts_jobs`: a disconnected direct-SSH runner is
        // still a valid default target because auto-offload connects it on
        // demand. So gate on the hard, non-connectivity reasons only
        // (capabilities, a failed/absent active-job poll, and capacity), and
        // score connectivity below rather than excluding it.
        let at_capacity = matches!(self.capacity, Some(capacity) if self.active_jobs >= capacity);
        let capacity_unknown = self.capacity.is_none() && self.active_jobs > 0;
        if !self.capabilities_ready
            || !self.active_jobs_available
            || self.stale_daemon
            || !self.admission_fresh
            || at_capacity
            || capacity_unknown
            || self.admission_failure_reason.as_deref() == Some("pressure")
        {
            return DefaultLabRunnerReadiness {
                eligible: false,
                score: 0,
            };
        }

        let mut score = 10;
        if self.connected {
            score += 100;
        }
        // A non-blocking identity warning ranks below every verified peer. A
        // missing lease still cannot pass the `admission_fresh` gate above.
        if self.unverified_daemon {
            score -= UNVERIFIED_DAEMON_SELECTION_PENALTY;
        }
        score -= self.active_jobs.min(50) as i32;

        DefaultLabRunnerReadiness {
            eligible: true,
            score,
        }
    }
}

pub(crate) fn default_lab_runner_availability() -> Result<Vec<RunnerAvailability>> {
    let mut availability: Vec<RunnerAvailability> = lab_runners()?
        .into_iter()
        .filter_map(|runner| {
            let status = status(&runner.id).ok()?;
            let policy = RunnerAdmissionPolicy::configured(Some(&runner), &status, None);
            Some(lab_runner_admission_candidate(&runner.id, &status, &policy).availability())
        })
        .collect();
    availability.sort_by(|a, b| a.runner_id.cmp(&b.runner_id));
    Ok(availability)
}

fn resolve_default_lab_runner_from_candidates(
    preferred: Option<&str>,
    candidates: impl IntoIterator<Item = DefaultLabRunnerCandidate>,
) -> Option<String> {
    let eligible: Vec<(DefaultLabRunnerCandidate, DefaultLabRunnerReadiness)> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let readiness = candidate.readiness();
            readiness.eligible.then_some((candidate, readiness))
        })
        .collect();

    let best_score = eligible
        .iter()
        .map(|(_, readiness)| readiness.score)
        .max()?;
    let best: Vec<DefaultLabRunnerCandidate> = eligible
        .into_iter()
        .filter(|(_, readiness)| readiness.score == best_score)
        .map(|(candidate, _)| candidate)
        .collect();

    if let Some(preferred) = preferred {
        if let Some(candidate) = best.iter().find(|candidate| candidate.id == preferred) {
            return Some(candidate.id.clone());
        }
    }

    // Equally ready runners are interchangeable: pick one deterministically
    // rather than refusing a ready Lab as unavailable.
    best.into_iter().map(|candidate| candidate.id).min()
}

pub fn create(json_spec: &str, skip_existing: bool) -> Result<CreateOutput<Runner>> {
    let roots = &homeboy_core::paths::PathRoots::from_environment()?;
    let raw = config::read_json_spec_to_string(json_spec)?;
    let value: Value = config::from_str(&raw)?;

    if let Some(items) = value.as_array() {
        let mut summary = BatchResult::new();
        for item in items {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            if skip_existing && load_in_roots(roots, &id).is_ok() {
                summary.record_skipped(id);
                continue;
            }

            match create_single_value_in_roots(roots, item.clone()) {
                Ok(result) => summary.record_created(result.id),
                Err(err) => summary.record_error(id, err.message),
            }
        }
        return Ok(CreateOutput::Bulk(summary));
    }

    Ok(CreateOutput::Single(create_single_value_in_roots(
        roots, value,
    )?))
}

/// Inspect a legacy runner configuration without resolving or rendering values.
pub fn secret_env_migration_plan(id: &str) -> Result<RunnerSecretEnvMigrationPlan> {
    let runner = load(id)?;
    Ok(secret_env_migration_plan_for_runner(&runner))
}

fn secret_env_migration_plan_for_runner(runner: &Runner) -> RunnerSecretEnvMigrationPlan {
    let location = if runner.kind == RunnerKind::Ssh {
        "server.runner.env"
    } else {
        "runner.env"
    };
    let mut entries = runner
        .env
        .keys()
        .filter(|key| server::is_likely_secret_env_key(key))
        .map(|key| RunnerSecretEnvMigrationEntry {
            key: key.clone(),
            location: location.to_string(),
            secret: runner_secret_name(&runner.id, key),
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| left.key.cmp(&right.key));
    RunnerSecretEnvMigrationPlan {
        runner_id: runner.id.clone(),
        entries,
    }
}

/// Move legacy plaintext env values into the OS keychain and atomically replace
/// each persisted value with a `secret_env` reference. Existing mappings are
/// never overwritten; any newly created mappings are removed if config save
/// fails, leaving the legacy config unchanged.
pub fn apply_secret_env_migration(id: &str) -> Result<RunnerSecretEnvMigrationPlan> {
    let plan = secret_env_migration_plan(id)?;
    if plan.is_empty() {
        return Ok(plan);
    }
    let mut runner = load(id)?;
    let mut created: Vec<String> = Vec::new();
    for entry in &plan.entries {
        if homeboy_core::keychain::get("runner", &entry.secret)?.is_some() {
            return Err(Error::validation_invalid_argument(
                "secret_env",
                format!("migration secret reference `{}` already exists", entry.secret),
                Some(entry.key.clone()),
                Some(vec!["Choose a different secret reference or remove the existing mapping before applying this migration.".to_string()]),
            ));
        }
        let value = runner
            .env
            .get(&entry.key)
            .expect("plan key exists in runner env");
        if let Err(error) = agent_task_secrets::set_keychain_secret(
            &entry.secret,
            value,
            Some("runner"),
            Some(&entry.secret),
        ) {
            for secret in created {
                let _ = agent_task_secrets::remove_secret_mapping(&secret, true);
            }
            return Err(error);
        }
        created.push(entry.secret.clone());
    }

    for entry in &plan.entries {
        runner.env.remove(&entry.key);
        runner.secret_env.insert(
            entry.key.clone(),
            RunnerSecretEnvRef {
                env: None,
                file: None,
                secret: Some(entry.secret.clone()),
            },
        );
    }

    let saved = match runner.kind {
        RunnerKind::Local => config::save(&runner),
        RunnerKind::Ssh => {
            let mut server = server::load(&runner.id)?;
            server.runner = Some(RunnerSpec::from_runner(&runner).into_server_runner());
            server::save(&server)
        }
    };
    if let Err(error) = saved {
        for secret in created {
            let _ = agent_task_secrets::remove_secret_mapping(&secret, true);
        }
        return Err(error);
    }
    Ok(plan)
}

fn runner_secret_name(runner_id: &str, key: &str) -> String {
    format!("runner/{runner_id}/{key}")
}

pub fn merge(id: Option<&str>, json_spec: &str, replace_fields: &[String]) -> Result<MergeOutput> {
    let raw = config::read_json_spec_to_string(json_spec)?;
    let parsed: Value = config::from_str(&raw)?;

    if parsed.is_array() {
        return config::merge::<Runner>(id, &raw, replace_fields);
    }

    let effective_id = id
        .map(String::from)
        .or_else(|| parsed.get("id").and_then(Value::as_str).map(String::from))
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "id",
                "Provide runner ID as argument or in JSON body",
                None,
                None,
            )
        })?;

    if let Ok(runner) = config::load::<Runner>(&effective_id) {
        if runner.kind == RunnerKind::Local {
            return Ok(MergeOutput::Single(config::merge_from_json::<Runner>(
                Some(&effective_id),
                &raw,
                replace_fields,
            )?));
        }
    }

    Ok(MergeOutput::Single(merge_server_runner(
        &effective_id,
        parsed,
        replace_fields,
    )?))
}

pub fn delete_safe(id: &str) -> Result<()> {
    if let Ok(runner) = config::load::<Runner>(id) {
        if runner.kind == RunnerKind::Local {
            return config::delete_safe::<Runner>(id);
        }
    }

    let mut server = server::load(id)?;
    if server.runner.is_none() {
        return Err(Error::runner_not_found(id.to_string(), vec![]));
    }
    server.runner = None;
    server::save(&server)
}

pub fn exists(id: &str) -> bool {
    config::load::<Runner>(id)
        .map(|runner| runner.kind == RunnerKind::Local)
        .unwrap_or(false)
        || load_server_runner(id).is_ok()
}

pub fn enable_server_runner(server_id: &str, patch: Value) -> Result<Runner> {
    let mut server = server::load(server_id)?;
    let mut runner = server.runner.unwrap_or_default();
    let patch = strip_runner_identity_fields(patch);
    if !matches!(patch.as_object(), Some(obj) if obj.is_empty()) {
        config::merge_config_with_map_replacement(
            &mut runner,
            patch,
            &[],
            Runner::REPLACEABLE_MAPS,
        )?;
    }
    validate_server_runner(server_id, &runner)?;
    let spec = RunnerSpec::from(runner);
    server.runner = Some(spec.clone().into_server_runner());
    server::save(&server)?;
    Ok(runner_from_spec(server_id, spec))
}

fn create_single_value_in_roots(
    roots: &homeboy_core::paths::PathRoots,
    value: Value,
) -> Result<CreateResult<Runner>> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::validation_invalid_argument("id", "Missing required field: id", None, None)
        })?
        .to_string();
    let mut runner: Runner = serde_json::from_value(value.clone())
        .map_err(|err| Error::validation_invalid_argument("json", err.to_string(), None, None))?;
    runner.set_id(id.clone());

    match runner.kind {
        RunnerKind::Local => {
            if config::exists_in_root::<Runner>(roots.config(), &id) {
                return Err(Error::validation_invalid_argument(
                    "runner.id",
                    format!("runner '{}' already exists", id),
                    Some(id),
                    None,
                ));
            }
            config::validate(&runner)?;
            config::save_in_root(roots.config(), &runner)?;
            Ok(CreateResult {
                id: runner.id.clone(),
                entity: runner,
            })
        }
        RunnerKind::Ssh => {
            let server_id = runner.server_id.as_deref().unwrap_or(&id);
            if server_id != id {
                return Err(Error::validation_invalid_argument(
                    "server_id",
                    "SSH runner IDs are server IDs; use the server ID as the runner ID",
                    Some(server_id.to_string()),
                    Some(vec![format!(
                        "Run `homeboy runner enable {server_id}` to make server '{server_id}' runner-capable."
                    )]),
                ));
            }
            let entity = enable_server_runner(&id, value)?;
            Ok(CreateResult { id, entity })
        }
    }
}

fn load_server_runner(id: &str) -> Result<Runner> {
    load_server_runner_in_root(&homeboy_core::paths::homeboy()?, id)
}

/// [`load_server_runner`] against an already-resolved config root.
fn load_server_runner_in_root(config_root: &std::path::Path, id: &str) -> Result<Runner> {
    let server = server::load_in_root(config_root, id)?;
    let runner = server
        .runner
        .ok_or_else(|| Error::runner_not_found(id.to_string(), vec![]))?;
    Ok(runner_from_server(id, runner))
}

fn runner_from_server(server_id: &str, runner: ServerRunner) -> Runner {
    runner_from_spec(server_id, RunnerSpec::from(runner))
}

fn runner_from_spec(server_id: &str, spec: RunnerSpec) -> Runner {
    spec.into_runner(
        server_id.to_string(),
        RunnerKind::Ssh,
        Some(server_id.to_string()),
    )
}

pub(crate) fn resolve_runner_secret_env(
    secret_env: &HashMap<String, RunnerSecretEnvRef>,
) -> Result<HashMap<String, String>> {
    let mut resolved = HashMap::new();
    for (name, source) in secret_env {
        let has_env = source
            .env
            .as_ref()
            .is_some_and(|value| !value.trim().is_empty());
        let has_file = source
            .file
            .as_ref()
            .is_some_and(|value| !value.trim().is_empty());
        let has_secret = source
            .secret
            .as_ref()
            .is_some_and(|value| !value.trim().is_empty());
        match (has_env, has_file, has_secret) {
            (true, false, false) => {
                let env_name = source.env.as_deref().unwrap_or_default();
                let value = std::env::var(env_name).map_err(|err| {
                    Error::validation_invalid_argument(
                        "secret_env",
                        format!("failed to read secret env ref for {name}: {err}"),
                        Some(env_name.to_string()),
                        Some(vec![
                            "Set the referenced environment variable on the runner process."
                                .to_string(),
                        ]),
                    )
                })?;
                resolved.insert(name.clone(), value);
            }
            (false, true, false) => {
                let raw_path = source.file.as_deref().unwrap_or_default();
                let path = shellexpand::tilde(raw_path).to_string();
                let value = std::fs::read_to_string(&path).map_err(|err| {
                    Error::internal_io(
                        err.to_string(),
                        Some(format!("read secret env file {path}")),
                    )
                })?;
                resolved.insert(
                    name.clone(),
                    value.trim_end_matches(['\r', '\n']).to_string(),
                );
            }
            (false, false, true) => {
                let secret_name = source.secret.as_deref().unwrap_or_default();
                let values = agent_task_secrets::resolve_secret_env(&[secret_name.to_string()])
                    .map_err(|err| {
                        Error::validation_invalid_argument(
                            "secret_env",
                            format!(
                                "failed to resolve Homeboy secret ref for {name}: {}",
                                err.message
                            ),
                            Some(secret_name.to_string()),
                            Some(vec![
                                "Configure the named Homeboy secret before running this runner job."
                                    .to_string(),
                            ]),
                        )
                    })?;
                let value = values
                    .into_iter()
                    .next()
                    .map(|(_, value)| value)
                    .ok_or_else(|| {
                        Error::validation_invalid_argument(
                            "secret_env",
                            format!("Homeboy secret ref for {name} resolved no value"),
                            Some(secret_name.to_string()),
                            None,
                        )
                    })?;
                resolved.insert(name.clone(), value);
            }
            (false, false, false) => {
                return Err(Error::validation_invalid_argument(
                    "secret_env",
                    format!("secret env ref for {name} requires env, file, or secret"),
                    Some(name.clone()),
                    None,
                ));
            }
            _ => {
                return Err(Error::validation_invalid_argument(
                    "secret_env",
                    format!(
                        "secret env ref for {name} must use exactly one of env, file, or secret"
                    ),
                    Some(name.clone()),
                    None,
                ));
            }
        }
    }
    Ok(resolved)
}

fn merge_server_runner(
    id: &str,
    mut patch: Value,
    replace_fields: &[String],
) -> Result<MergeResult> {
    let mut server = server::load(id)?;
    let mut runner = server.runner.unwrap_or_default();
    if let Some(obj) = patch.as_object_mut() {
        obj.remove("id");
        obj.remove("kind");
        obj.remove("server_id");
    }
    let result = config::merge_config_with_map_replacement(
        &mut runner,
        patch,
        replace_fields,
        Runner::REPLACEABLE_MAPS,
    )?;
    validate_server_runner(id, &runner)?;
    server.runner = Some(runner);
    server::save(&server)?;
    Ok(MergeResult {
        id: id.to_string(),
        updated_fields: result.updated_fields,
    })
}

fn strip_runner_identity_fields(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.remove("id");
        obj.remove("kind");
        obj.remove("server_id");
    }
    value
}

fn validate_server_runner(server_id: &str, runner: &ServerRunner) -> Result<()> {
    server::validate_runner_settings(
        &runner.settings,
        "concurrency_limit",
        Some(server_id.to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_core::daemon::{DaemonFreshnessReport, DaemonStaleReasonCode};

    fn test_policy(capacity: Option<usize>, exact_version: bool) -> RunnerAdmissionPolicy {
        RunnerAdmissionPolicy {
            capacity,
            capabilities_ready: true,
            exact_version,
        }
    }

    #[test]
    fn observed_build_identity_proves_the_homeboy_runtime_without_a_probe() {
        homeboy_core::test_support::with_isolated_home(|_| {
            // The runner is not configured, so any capability probe would fail.
            let mut status = skewed_runner_status("1.0.0".to_string());
            let ready = |status: &RunnerStatusReport| {
                RunnerAdmissionPolicy::configured(None, status, None).capabilities_ready
            };
            assert!(!ready(&status));
            status.configured_job_binary_build_identity =
                Some("homeboy 1.0.0+0123456789ab".to_string());
            assert!(ready(&status));
        });
    }

    #[test]
    fn wait_target_is_the_preferred_runner_or_the_only_runner() {
        let runners = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        assert_eq!(
            lab_runner_wait_target_from(Some("lab-b"), runners(&["lab-a", "lab-b"])),
            Some("lab-b".to_string())
        );
        assert_eq!(
            lab_runner_wait_target_from(Some("gone"), runners(&["lab-a"])),
            Some("lab-a".to_string())
        );
        assert_eq!(
            lab_runner_wait_target_from(None, runners(&["lab-a", "lab-b"])),
            None,
            "an ambiguous runner set names no wait target"
        );
        assert_eq!(lab_runner_wait_target_from(None, Vec::new()), None);
    }

    #[test]
    fn replay_policy_includes_override_and_persist_all_effective_exclusions() {
        let source = tempfile::tempdir().expect("source");
        std::fs::create_dir(source.path().join("source-output")).expect("source output");
        std::fs::write(source.path().join(".gitignore"), "source-output/\n")
            .expect("source policy");
        for path in [".env", "source-output/generated.txt", "runner-output"] {
            std::fs::write(source.path().join(path), path).expect("write included input");
        }
        let runner: Runner = serde_json::from_value(serde_json::json!({
            "kind": "local",
            "policy": {
                "snapshot_excludes": ["runner-output"],
                "snapshot_includes": [".env", "source-output/generated.txt", "runner-output"],
            },
        }))
        .expect("runner policy");

        let effective = generic_lab_replay_transfer_excludes(&runner, source.path());
        for overridden in [".env", "source-output", "source-output/**", "runner-output"] {
            assert!(!effective.contains(&overridden.to_string()));
        }
        let replay = workspace::immutable_replay_snapshot(source.path(), &effective)
            .expect("replay artifact");
        assert_eq!(
            generic_lab_replay_identity_excludes(&replay.identity).expect("persisted policy"),
            effective
        );
        for path in [".env", "source-output/generated.txt", "runner-output"] {
            assert!(
                replay.path().join(path).is_file(),
                "{path} must be included"
            );
        }
    }

    #[test]
    fn admission_snapshot_keeps_identity_and_rotation_decisions_on_one_observation() {
        let status = RunnerStatusReport {
            runner_id: "homeboy-lab".to_string(),
            connected: true,
            state: RunnerSessionState::Connected,
            session: None,
            stale_daemon: Some(RunnerStaleDaemonWarning::new(
                "homeboy-lab",
                "old".to_string(),
                "current".to_string(),
                None,
                Some("current".to_string()),
            )),
            configured_job_binary_build_identity: None,
            daemon_freshness: Some(DaemonFreshnessReport {
                fresh: false,
                stale_reason_code: Some(DaemonStaleReasonCode::LabContractVersionMismatch),
                restartable: true,
                lease_id: Some("lease-current".to_string()),
                pid: Some(1),
                recovery_evidence: None,
                ownership_evidence: None,
                daemon_version: None,
                daemon_build_identity: None,
                runtime_paths: None,
                active_jobs: 0,
                termination_evidence: None,
                repair_plan: Vec::new(),
            }),
            active_jobs: Vec::new(),
            active_runner_jobs: Vec::new(),
            stale_runner_jobs: Vec::new(),
            active_job_count: 0,
            stale_runner_job_count: 0,
            active_job_state: RunnerActiveJobState::Available,
            active_job_source: None,
            active_job_error: None,
            active_job_recovery_evidence: None,
            recent_observation_failure: None,
            session_path: "test".to_string(),
        };
        let snapshot =
            runner_admission_snapshot_for_status(status, RunnerAdmissionReadiness::Observation);

        assert!(snapshot.summary.daemon_compatible);
        assert!(snapshot.summary.safe_to_rotate);
        assert_eq!(snapshot.summary, snapshot.status.admission_summary());
    }

    #[test]
    fn admission_snapshot_healthy_connected_lab_runner_accepts_jobs() {
        let status = RunnerStatusReport {
            runner_id: "homeboy-lab".to_string(),
            connected: true,
            state: RunnerSessionState::Connected,
            session: None,
            stale_daemon: None,
            configured_job_binary_build_identity: None,
            daemon_freshness: Some(DaemonFreshnessReport {
                fresh: true,
                stale_reason_code: None,
                restartable: false,
                lease_id: Some("lease-test".to_string()),
                pid: Some(42),
                recovery_evidence: Some(homeboy_core::daemon::DaemonRecoveryEvidence::Recoverable),
                ownership_evidence: None,
                daemon_version: None,
                daemon_build_identity: None,
                runtime_paths: None,
                active_jobs: 0,
                termination_evidence: None,
                repair_plan: Vec::new(),
            }),
            active_jobs: Vec::new(),
            active_runner_jobs: Vec::new(),
            stale_runner_jobs: Vec::new(),
            active_job_count: 0,
            stale_runner_job_count: 0,
            active_job_state: RunnerActiveJobState::Available,
            active_job_source: None,
            active_job_error: None,
            active_job_recovery_evidence: None,
            recent_observation_failure: None,
            session_path: "test".to_string(),
        };

        let snapshot =
            runner_admission_snapshot_for_status(status, RunnerAdmissionReadiness::Observation);

        assert!(snapshot.summary.accepting_jobs);
    }

    #[test]
    fn admission_snapshot_stale_idle_lab_runner_is_safe_to_rotate_but_not_admitted() {
        let status = RunnerStatusReport {
            runner_id: "homeboy-lab".to_string(),
            connected: true,
            state: RunnerSessionState::Connected,
            session: None,
            stale_daemon: Some(RunnerStaleDaemonWarning::new(
                "homeboy-lab",
                "old".to_string(),
                "current".to_string(),
                None,
                Some("homeboy 0.371.0+d1a1a6d2092f250780ccf40a57a12becff2a164f".to_string()),
            )),
            configured_job_binary_build_identity: None,
            daemon_freshness: Some(DaemonFreshnessReport {
                fresh: false,
                stale_reason_code: Some(DaemonStaleReasonCode::LabContractVersionMismatch),
                restartable: true,
                lease_id: Some("lease-current".to_string()),
                pid: Some(1),
                recovery_evidence: Some(homeboy_core::daemon::DaemonRecoveryEvidence::Recoverable),
                ownership_evidence: None,
                daemon_version: None,
                daemon_build_identity: None,
                runtime_paths: None,
                active_jobs: 0,
                termination_evidence: None,
                repair_plan: vec![homeboy_core::daemon::DaemonRepairStep::executable(
                    crate::daemon_repair::RUNNER_REFRESH_HOMEBOY,
                    crate::daemon_repair::refresh_homeboy_action_for_ref(
                        "homeboy-lab",
                        Some("d1a1a6d2092f250780ccf40a57a12becff2a164f"),
                    ),
                )],
            }),
            active_jobs: Vec::new(),
            active_runner_jobs: Vec::new(),
            stale_runner_jobs: Vec::new(),
            active_job_count: 0,
            stale_runner_job_count: 0,
            active_job_state: RunnerActiveJobState::Available,
            active_job_source: None,
            active_job_error: None,
            active_job_recovery_evidence: None,
            recent_observation_failure: None,
            session_path: "test".to_string(),
        };

        let snapshot =
            runner_admission_snapshot_for_status(status, RunnerAdmissionReadiness::Observation);

        assert!(!snapshot.summary.accepting_jobs);
        assert!(snapshot.summary.safe_to_rotate);
        assert_eq!(
            snapshot.summary.next_action.as_deref(),
            Some(
                "homeboy runner refresh-homeboy homeboy-lab --ref d1a1a6d2092f250780ccf40a57a12becff2a164f"
            )
        );
    }

    #[test]
    fn register_runner_config_entity_participates_in_collision_detection() {
        // Runner is no longer hard-coded into core's config-entity seed; it
        // self-registers. Guard the collision invariant: after registration the
        // runner entity type is present, and registration is idempotent.
        register_runner_config_entity();
        register_runner_config_entity();
        let registered = homeboy_core::config::registered_config_entity_types();
        assert_eq!(
            registered
                .iter()
                .filter(|entity_type| **entity_type == Runner::ENTITY_TYPE)
                .count(),
            1,
            "runner entity type must be registered exactly once, got: {registered:?}"
        );
    }

    fn default_lab_candidate(id: &str, connected: bool) -> DefaultLabRunnerCandidate {
        DefaultLabRunnerCandidate {
            id: id.to_string(),
            connected,
            capacity: None,
            stale_daemon: false,
            unverified_daemon: false,
            freshness_observation_unavailable: false,
            admission_fresh: true,
            admission_failure_reason: None,
            admission_remediation: None,
            active_jobs: 0,
            queued_jobs: 0,
            active_jobs_available: true,
            capabilities_ready: true,
        }
    }

    fn skewed_runner_status(version: String) -> RunnerStatusReport {
        RunnerStatusReport {
            runner_id: "homeboy-lab".to_string(),
            connected: true,
            state: RunnerSessionState::Connected,
            session: Some(RunnerSession {
                runner_id: "homeboy-lab".to_string(),
                mode: RunnerTunnelMode::DirectSsh,
                role: RunnerSessionRole::Controller,
                server_id: None,
                controller_id: Some("controller".to_string()),
                broker_url: None,
                remote_daemon_address: None,
                local_port: None,
                local_url: None,
                tunnel_pid: None,
                tunnel_process_start_identity: None,
                proxy_forward: None,
                remote_daemon_pid: Some(42),
                remote_daemon_lease_id: Some("lease".to_string()),
                homeboy_version: version,
                homeboy_build_identity: None,
                machine_id: None,
                connected_at: "2026-08-24T00:00:00Z".to_string(),
                worker_identity: Some("worker".to_string()),
                worker_pid: Some(43),
                last_seen_at: Some("2026-08-24T00:00:01Z".to_string()),
            }),
            stale_daemon: None,
            configured_job_binary_build_identity: None,
            daemon_freshness: Some(homeboy_core::daemon::DaemonFreshnessReport {
                fresh: true,
                stale_reason_code: None,
                restartable: false,
                lease_id: Some("lease".to_string()),
                pid: Some(42),
                recovery_evidence: None,
                ownership_evidence: None,
                daemon_version: None,
                daemon_build_identity: None,
                runtime_paths: None,
                active_jobs: 0,
                termination_evidence: None,
                repair_plan: Vec::new(),
            }),
            active_jobs: Vec::new(),
            active_runner_jobs: Vec::new(),
            stale_runner_jobs: Vec::new(),
            active_job_count: 0,
            stale_runner_job_count: 0,
            active_job_state: RunnerActiveJobState::Available,
            active_job_source: None,
            active_job_error: None,
            active_job_recovery_evidence: None,
            recent_observation_failure: None,
            session_path: "fixture".to_string(),
        }
    }

    fn patch_drift_version() -> String {
        let controller = homeboy_product_identity::product_version();
        let mut parts = controller.split('.');
        let major = parts.next().expect("major");
        let minor = parts.next().expect("minor");
        let patch = parts
            .next()
            .and_then(|part| {
                part.chars()
                    .take_while(|character| character.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or_default();
        format!("{major}.{minor}.{}", patch.wrapping_add(1))
    }

    /// Exact-version admission refusing a runner already on the release of
    /// the controller's version (the controller is a different build) must
    /// not tell the operator to refresh the runner to that release.
    #[test]
    fn exact_build_refusal_on_the_same_release_converges_on_the_controller() {
        let controller = "homeboy 0.554.18+e1d3bf4e1ed9";
        let mut status = skewed_runner_status("0.554.18".to_string());
        status.session.as_mut().unwrap().homeboy_build_identity =
            Some("homeboy 0.554.18+a382ec300c65".to_string());

        let readiness =
            crate::controller_identity::with_converging_controller(Some(controller), || {
                runner_readiness_for_status(&status, &test_policy(Some(2), true))
            });

        assert!(readiness.available_runner_ids.is_empty());
        assert_eq!(
            readiness.remediation_commands,
            vec!["homeboy upgrade --version v0.554.18".to_string()]
        );
    }

    #[test]
    fn status_availability_agrees_with_admission_for_pressure_blocked_runner() {
        let mut status =
            skewed_runner_status(homeboy_product_identity::product_version().to_string());
        status.daemon_freshness.as_mut().unwrap().runtime_paths =
            Some(homeboy_core::daemon::DaemonRuntimeSnapshot {
                pressure_thresholds: Default::default(),
                pressure: Some(homeboy_core::runner_pressure::RunnerPressure {
                    cpu: Some(10_900),
                    load_fallback: true,
                    admission_reason: Some("pressure".to_string()),
                    ..Default::default()
                }),
                loaded_at: "2026-11-09T14:39:00Z".to_string(),
                paths: Vec::new(),
            });

        let status_view = runner_admission_snapshot_for_status(
            status.clone(),
            RunnerAdmissionReadiness::Policy(test_policy(Some(2), false)),
        )
        .summary;
        let admission = lab_runner_readiness_from_candidates(
            Some("homeboy-lab"),
            vec![lab_runner_admission_candidate(
                "homeboy-lab",
                &status,
                &test_policy(Some(2), false),
            )],
        );

        assert!(admission.available_runner_ids.is_empty());
        assert_eq!(admission.state, LabRunnerReadinessState::CapacityBlocked);
        assert_eq!(status_view.accepts_jobs, Some(false));
        assert!(!status_view.accepting_jobs);
        assert_eq!(status_view.reasons, admission.reasons);
        assert!(status_view.reasons.contains(&"pressure".to_string()));
        let rendered = serde_json::to_value(&status_view).unwrap();
        assert_eq!(rendered["accepts_jobs"], false);
        assert_eq!(rendered["reasons"], serde_json::json!(status_view.reasons));
    }

    fn daemon_job(job_id: &str, status: &str) -> homeboy_core::api_jobs::ActiveRunnerJobSummary {
        serde_json::from_value(serde_json::json!({
            "runner_id": "homeboy-lab", "job_id": job_id, "operation": "runner.exec",
            "source": "runner-daemon", "kind": "runner.exec", "status": status,
            "command": "fixture", "started_at_ms": 0, "elapsed_ms": 0
        }))
        .expect("active runner job fixture")
    }

    fn status_with_daemon_jobs(running: usize, queued: usize) -> RunnerStatusReport {
        let mut status =
            skewed_runner_status(homeboy_product_identity::product_version().to_string());
        status.active_jobs = (0..running)
            .map(|index| daemon_job(&format!("running-{index}"), "running"))
            .chain((0..queued).map(|index| daemon_job(&format!("queued-{index}"), "queued")))
            .collect();
        status.active_job_count = running + queued;
        status.active_job_state = RunnerActiveJobState::Available;
        status
    }

    #[test]
    fn queued_daemon_jobs_do_not_hold_capacity_slots() {
        // #19863: 27 queued gate jobs behind 11 running ones reported
        // "38 of 24 slots held" and refused every Cook with capacity_reached.
        let status = status_with_daemon_jobs(1, 3);
        let policy = test_policy(Some(2), false);

        assert_eq!(status.capacity_held_job_count(), 1);
        assert_eq!(status.queued_job_count(), 3);
        let admission = runner_readiness_for_status(&status, &policy);
        let snapshot =
            runner_admission_snapshot_for_status(status, RunnerAdmissionReadiness::Policy(policy));

        assert_eq!(admission.state, LabRunnerReadinessState::ConnectedReady);
        assert!(!admission.reasons.contains(&"capacity_reached".to_string()));
        assert_eq!(snapshot.summary.accepts_jobs, Some(true));
        // The live count still includes queued jobs; held slots do not.
        assert_eq!(snapshot.summary.active_job_count, Some(4));
        assert_eq!(snapshot.summary.live_daemon_job_count, Some(4));
        assert_eq!(snapshot.summary.held_slot_count, Some(1));
        assert_eq!(snapshot.summary.queued_job_count, Some(3));
    }

    #[test]
    fn running_daemon_jobs_at_the_limit_still_reach_capacity() {
        let status = status_with_daemon_jobs(2, 3);
        let policy = test_policy(Some(2), false);

        let admission = runner_readiness_for_status(&status, &policy);
        let snapshot =
            runner_admission_snapshot_for_status(status, RunnerAdmissionReadiness::Policy(policy));

        assert!(admission.available_runner_ids.is_empty());
        assert!(admission.reasons.contains(&"capacity_reached".to_string()));
        assert_eq!(snapshot.summary.accepts_jobs, Some(false));
        assert_eq!(snapshot.summary.held_slot_count, Some(2));
    }

    #[test]
    fn a_runner_with_only_queued_jobs_is_not_idle() {
        let mut candidate = default_lab_candidate("homeboy-lab", true);
        assert!(candidate.is_idle());
        candidate.queued_jobs = 2;
        assert!(!candidate.is_idle(), "queued work blocks idle repair");
    }

    #[test]
    fn readiness_list_status_and_admission_agree_for_the_same_input() {
        let ready = skewed_runner_status(homeboy_product_identity::product_version().to_string());
        let mut unobserved = ready.clone();
        unobserved.daemon_freshness = None;

        for (status, state, label) in [
            (ready, LabRunnerReadinessState::ConnectedReady, "accepting"),
            (
                unobserved,
                LabRunnerReadinessState::ReadinessUnobserved,
                "readiness_unobserved",
            ),
        ] {
            let admission = runner_readiness_for_status(&status, &test_policy(Some(2), false));
            let snapshot = runner_admission_snapshot_for_status(
                status,
                RunnerAdmissionReadiness::Policy(test_policy(Some(2), false)),
            );

            assert_eq!(admission.state, state);
            assert_eq!(
                snapshot.summary.readiness_state.as_deref(),
                Some(state.as_str())
            );
            assert_eq!(
                snapshot.summary.accepts_jobs,
                Some(!admission.available_runner_ids.is_empty())
            );
            assert_eq!(snapshot.summary.reasons, admission.reasons);
            assert_eq!(snapshot.admission_label(), label);
        }
    }

    #[test]
    fn connected_ready_selects_only_from_available_runners() {
        for preferred in [None, Some("lab-a"), Some("lab-b")] {
            let disconnected = default_lab_candidate("lab-a", false);
            let mut ready = default_lab_candidate("lab-b", true);
            ready.unverified_daemon = true;
            ready.active_jobs = 50;
            ready.capacity = Some(100);
            let readiness =
                lab_runner_readiness_from_candidates(preferred, vec![disconnected, ready]);

            assert_eq!(readiness.state, LabRunnerReadinessState::ConnectedReady);
            assert_eq!(readiness.available_runner_ids, ["lab-b"]);
            assert_eq!(readiness.selected_runner_id.as_deref(), Some("lab-b"));
        }
    }

    #[test]
    fn placement_accepts_recorded_daemon_identity_drift() {
        let mut status =
            skewed_runner_status(homeboy_product_identity::product_version().to_string());
        status.session.as_mut().unwrap().homeboy_build_identity =
            Some("homeboy 0.435.6+de88dcd".to_string());
        let candidate =
            lab_runner_admission_candidate("homeboy-lab", &status, &test_policy(Some(1), false));
        let readiness = lab_runner_readiness_from_candidates(None, vec![candidate]);

        assert_eq!(readiness.state, LabRunnerReadinessState::ConnectedReady);
        assert_eq!(readiness.selected_runner_id.as_deref(), Some("homeboy-lab"));
        assert!(readiness.remediation_commands.is_empty());
    }

    #[test]
    fn current_release_refresh_respects_exact_version_admission() {
        let status = skewed_runner_status(patch_drift_version());
        let candidate =
            lab_runner_admission_candidate("homeboy-lab", &status, &test_policy(Some(1), true));
        let readiness = lab_runner_readiness_from_candidates(None, vec![candidate]);

        assert_eq!(readiness.state, LabRunnerReadinessState::Stale);
        assert!(readiness.selected_runner_id.is_none());
    }

    #[test]
    fn admission_refresh_continues_past_a_failed_runner_to_ready_capacity() {
        let readiness = lab_runner_readiness_from_refresh_observations(
            None,
            vec![
                Err(homeboy_core::error::Error::new(
                    homeboy_core::error::ErrorCode::RemoteCommandTimeout,
                    "lab-a timed out",
                    serde_json::Value::Null,
                )),
                Ok(default_lab_candidate("lab-b", true)),
            ],
        )
        .expect("a later ready runner must win admission");

        assert_eq!(readiness.selected_runner_id.as_deref(), Some("lab-b"));
        assert_eq!(readiness.available_runner_ids, ["lab-b"]);
    }

    #[test]
    fn admission_refresh_preserves_authoritative_blocked_observation() {
        let mut full = default_lab_candidate("lab-b", true);
        full.capacity = Some(1);
        full.active_jobs = 1;
        let readiness = lab_runner_readiness_from_refresh_observations(
            None,
            vec![
                Err(homeboy_core::error::Error::new(
                    homeboy_core::error::ErrorCode::RemoteCommandTimeout,
                    "lab-a timed out",
                    serde_json::Value::Null,
                )),
                Ok(full),
            ],
        )
        .expect("an authoritative observation must not be discarded");

        assert_eq!(readiness.state, LabRunnerReadinessState::CapacityBlocked);
        assert_eq!(readiness.reasons, ["capacity_reached"]);
    }

    #[test]
    fn admission_refresh_reports_unobserved_readiness_when_every_observation_times_out() {
        let readiness = lab_runner_readiness_from_refresh_observations(
            Some("lab-a"),
            vec![Err(homeboy_core::error::Error::new(
                homeboy_core::error::ErrorCode::RemoteCommandTimeout,
                "lab-a timed out",
                serde_json::Value::Null,
            ))],
        )
        .expect("a timed-out probe is unobserved readiness");

        assert_eq!(
            readiness.state,
            LabRunnerReadinessState::ReadinessUnobserved
        );
        assert_eq!(readiness.selected_runner_id.as_deref(), Some("lab-a"));
        assert_eq!(readiness.reasons, ["status_probe_timeout"]);
        assert!(readiness.available_runner_ids.is_empty());

        let restarting = lab_runner_readiness_from_refresh_observations(
            None,
            vec![Err(homeboy_core::error::Error::new(
                homeboy_core::error::ErrorCode::RunnerLabTransportFailure,
                "lab-a unreachable while its daemon restarts",
                serde_json::Value::Null,
            ))],
        )
        .expect("a lost transport is unobserved readiness, not a refusal");
        assert_eq!(
            restarting.state,
            LabRunnerReadinessState::ReadinessUnobserved
        );
        assert_eq!(restarting.reasons, ["status_probe_transport_failure"]);

        let error = lab_runner_readiness_from_refresh_observations(
            None,
            vec![Err(homeboy_core::error::Error::new(
                homeboy_core::error::ErrorCode::ValidationInvalidArgument,
                "lab-a rejected the probe",
                serde_json::Value::Null,
            ))],
        )
        .expect_err("a definitive probe failure is not unobserved readiness");
        assert_eq!(
            error.details["runner_failures"][0]["code"],
            homeboy_core::error::ErrorCode::ValidationInvalidArgument.as_str()
        );
    }

    #[test]
    fn admission_refresh_classifies_unobserved_and_absent_evidence() {
        let mut status = skewed_runner_status(patch_drift_version());
        status.active_job_state = RunnerActiveJobState::Unavailable;
        let mut unavailable = status.daemon_freshness.take().unwrap();
        unavailable.fresh = false;
        unavailable.lease_id = None;
        unavailable.stale_reason_code =
            Some(homeboy_core::daemon::DaemonStaleReasonCode::ObservationUnavailable);
        let policy = test_policy(Some(1), false);

        for freshness in [None, Some(unavailable)] {
            status.daemon_freshness = freshness;
            let candidate = lab_runner_admission_candidate(&status.runner_id, &status, &policy);
            let unobserved =
                lab_runner_readiness_from_refresh_observations(None, vec![Ok(candidate)])
                    .expect("unobserved freshness remains classified");
            assert_eq!(
                unobserved.state,
                LabRunnerReadinessState::ReadinessUnobserved
            );
            assert!(unobserved.available_runner_ids.is_empty());
            for reason in TRANSIENT_READINESS_REASONS {
                assert!(unobserved.reasons.iter().any(|reported| reported == reason));
            }
            assert_eq!(
                unobserved.remediation_commands,
                ["homeboy runner status homeboy-lab"]
            );
        }

        status.connected = false;
        status.state = RunnerSessionState::Disconnected;
        let disconnected = runner_readiness_for_status(&status, &policy);
        assert_eq!(disconnected.state, LabRunnerReadinessState::Disconnected);
        assert_eq!(
            disconnected.remediation_commands,
            ["homeboy runner connect homeboy-lab"]
        );

        let absent = lab_runner_readiness_from_refresh_observations(None, Vec::new())
            .expect("an empty bounded inventory is an absence observation");
        assert_eq!(absent.state, LabRunnerReadinessState::Absent);
        assert!(absent.selected_runner_id.is_none());
    }

    /// #11106's counter-property. An `unverified` daemon must rank below a
    /// verified peer without fencing it: unverified is missing evidence, not
    /// proof of staleness (#11101).
    #[test]
    fn unverified_runner_ranks_below_verified_without_dropping_out() {
        let mut unverified = default_lab_candidate("lab-unverified", true);
        unverified.unverified_daemon = true;

        let readiness = unverified.readiness();
        assert!(
            readiness.eligible,
            "an unverified runner is not a stale runner and must stay selectable"
        );
        let verified = default_lab_candidate("lab-verified", true);
        assert!(
            readiness.score < verified.readiness().score,
            "unverified must rank strictly below an otherwise identical verified runner"
        );
        assert!(readiness.score > 0);

        // Alone, it is still the default: a deprioritized runner is not an
        // absent one.
        assert_eq!(
            resolve_default_lab_runner_from_candidates(None, vec![unverified.clone()]).as_deref(),
            Some("lab-unverified")
        );
        // Against a verified peer, the verified one wins.
        assert_eq!(
            resolve_default_lab_runner_from_candidates(None, vec![unverified.clone(), verified])
                .as_deref(),
            Some("lab-verified")
        );

        // And it is reported, not silent.
        let readiness = lab_runner_readiness_from_candidates(None, vec![unverified]);
        assert_eq!(readiness.state, LabRunnerReadinessState::ConnectedReady);
        assert!(readiness.reasons.contains(&"daemon_unverified".to_string()));
        assert_eq!(readiness.available_runner_ids, ["lab-unverified"]);

        // A *proven* mismatch still fences, so the two states never converge.
        let mut stale = default_lab_candidate("lab-stale", true);
        stale.stale_daemon = true;
        assert!(!stale.readiness().eligible);
    }

    #[test]
    fn lab_runner_readiness_distinguishes_absent_ready_ineligible_stale_and_capacity() {
        let absent = lab_runner_readiness_from_candidates(None, Vec::new());
        assert_eq!(absent.state, LabRunnerReadinessState::Absent);
        assert_eq!(
            absent.remediation_commands,
            ["homeboy runner connect <runner-id>"]
        );

        let mut jobs_unknown = default_lab_candidate("lab", true);
        jobs_unknown.active_jobs_available = false;
        let jobs_unknown = lab_runner_readiness_from_candidates(None, vec![jobs_unknown]);
        assert_eq!(
            jobs_unknown.state,
            LabRunnerReadinessState::ReadinessUnobserved
        );
        assert!(jobs_unknown
            .reasons
            .contains(&"active_jobs_unavailable".to_string()));
        assert_eq!(
            jobs_unknown.remediation_commands,
            ["homeboy runner status lab"]
        );

        let ready =
            lab_runner_readiness_from_candidates(None, vec![default_lab_candidate("ready", true)]);
        assert_eq!(ready.state, LabRunnerReadinessState::ConnectedReady);
        assert_eq!(ready.selected_runner_id.as_deref(), Some("ready"));
        assert_eq!(ready.available_runner_ids, ["ready"]);

        let mut ineligible = default_lab_candidate("ineligible", true);
        ineligible.active_jobs = 1;
        let ineligible = lab_runner_readiness_from_candidates(None, vec![ineligible]);
        assert_eq!(
            ineligible.state,
            LabRunnerReadinessState::ConnectedIneligible
        );
        assert!(ineligible.reasons.contains(&"capacity_unknown".to_string()));
        assert_eq!(
            ineligible.remediation_commands,
            ["homeboy runner status ineligible"]
        );

        let mut stale = default_lab_candidate("stale", true);
        stale.stale_daemon = true;
        let stale = lab_runner_readiness_from_candidates(None, vec![stale]);
        assert_eq!(stale.state, LabRunnerReadinessState::Stale);
        assert_eq!(
            stale.remediation_commands,
            ["homeboy runner doctor stale --scope lab-offload"]
        );

        let mut version_mismatch = default_lab_candidate("version-mismatch", true);
        version_mismatch.admission_fresh = false;
        version_mismatch.admission_remediation =
            Some("homeboy runner refresh-homeboy version-mismatch".to_string());
        let version_mismatch = lab_runner_readiness_from_candidates(None, vec![version_mismatch]);
        assert_eq!(version_mismatch.state, LabRunnerReadinessState::Stale);
        assert_eq!(
            version_mismatch.remediation_commands,
            ["homeboy runner refresh-homeboy version-mismatch"]
        );

        let mut status = skewed_runner_status(patch_drift_version());
        let mut stale_status = status.clone();
        stale_status.daemon_freshness.as_mut().unwrap().fresh = false;
        let policy = test_policy(Some(1), false);
        let stale_lease = runner_readiness_for_status(&stale_status, &policy);
        assert_eq!(stale_lease.state, LabRunnerReadinessState::Stale);
        assert_eq!(
            stale_lease.remediation_commands,
            ["homeboy runner connect homeboy-lab"]
        );

        status.daemon_freshness.as_mut().unwrap().lease_id = None;
        let lease_missing = runner_readiness_for_status(&status, &policy);
        assert_eq!(
            lease_missing.state,
            LabRunnerReadinessState::ConnectedIneligible
        );
        assert!(lease_missing.available_runner_ids.is_empty());
        assert!(lease_missing
            .reasons
            .contains(&"daemon_freshness_unavailable".to_string()));
        assert_eq!(
            lease_missing.remediation_commands,
            ["homeboy runner connect homeboy-lab"]
        );

        let mut full = default_lab_candidate("full", true);
        full.capacity = Some(1);
        full.active_jobs = 1;
        let full = lab_runner_readiness_from_candidates(None, vec![full]);
        assert_eq!(full.state, LabRunnerReadinessState::CapacityBlocked);
        assert!(full.reasons.contains(&"capacity_reached".to_string()));

        let mut pressured = default_lab_candidate("pressured", true);
        pressured.admission_failure_reason = Some("pressure".into());
        let pressured = lab_runner_readiness_from_candidates(None, vec![pressured]);
        assert_eq!(pressured.state, LabRunnerReadinessState::CapacityBlocked);
        assert_eq!(pressured.reasons, ["pressure"]);
    }

    fn create_ssh_runner(id: &str) {
        server::create(
            &format!(r#"{{"id":"{id}","host":"192.168.86.63","user":"user"}}"#),
            false,
        )
        .expect("create server");
        create(&format!(r#"{{"id":"{id}","kind":"ssh"}}"#), false)
            .expect("enable runner capability");
    }

    #[test]
    fn runner_registry_persists_local_runner_and_trust_policy() {
        crate::test_support::with_isolated_home(|_| {
            let spec = r#"{
                "id": "lab-local",
                "kind": "local",
                "workspace_root": "/Users/user/Developer",
                "homeboy_path": "/usr/local/bin/homeboy",
                "daemon": true,
                "concurrency_limit": 2,
                "artifact_policy": "copy",
                "env": {"RUST_LOG": "info"},
                "resources": {"cpu": 8},
                "policy": {
                    "accepted_peer_ids": ["extra-chill"],
                    "allowed_commands": ["test", "bench"],
                    "allow_raw_exec": false,
                    "artifact_policy": "metadata"
                }
            }"#;

            create(spec, false).expect("create runner");
            let runner = load("lab-local").expect("load runner");

            assert_eq!(runner.id, "lab-local");
            assert_eq!(runner.kind, RunnerKind::Local);
            assert_eq!(runner.server_id, None);
            assert_eq!(
                runner.workspace_root.as_deref(),
                Some("/Users/user/Developer")
            );
            assert_eq!(runner.settings.concurrency_limit, Some(2));
            assert_eq!(runner.env.get("RUST_LOG").map(String::as_str), Some("info"));
            assert_eq!(runner.resources.get("cpu"), Some(&Value::from(8)));
            assert_eq!(runner.policy.accepted_peer_ids, vec!["extra-chill"]);
            assert_eq!(runner.policy.allowed_commands, vec!["test", "bench"]);
            assert_eq!(runner.policy.allow_raw_exec, Some(false));
            assert_eq!(runner.policy.artifact_policy.as_deref(), Some("metadata"));
            assert!(serde_json::to_value(&runner)
                .expect("serialize policy")
                .pointer("/policy/allow_homeboy_convergence")
                .is_none());
        });
    }

    #[test]
    fn builtin_local_runner_does_not_require_registry_entry() {
        crate::test_support::with_isolated_home(|_| {
            let runner = load("local").expect("load local runner");

            assert_eq!(runner.id, "local");
            assert_eq!(runner.kind, RunnerKind::Local);
            assert_eq!(runner.server_id, None);
            assert!(runner.workspace_root.is_some());
        });
    }

    #[test]
    fn runner_lookup_and_list_resolve_current_lab_execution_context() {
        crate::test_support::with_isolated_home(|_| {
            let execution_runner = homeboy_core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV;
            let previous = std::env::var_os(execution_runner);
            std::env::set_var(execution_runner, "homeboy-lab");

            let runner = load("homeboy-lab").expect("nested lookup resolves current runner");
            let listed = list().expect("nested runner list resolves current runner");

            match previous {
                Some(value) => std::env::set_var(execution_runner, value),
                None => std::env::remove_var(execution_runner),
            }

            assert_eq!(runner.id, "homeboy-lab");
            assert_eq!(runner.kind, RunnerKind::Local);
            assert!(listed.iter().any(|runner| runner.id == "homeboy-lab"));
        });
    }

    #[test]
    fn ssh_runner_is_server_capability() {
        crate::test_support::with_isolated_home(|_| {
            server::create(
                r#"{"id":"homeboy-lab","host":"192.168.86.63","user":"user"}"#,
                false,
            )
            .expect("create server");

            create(
                r#"{
                    "id":"homeboy-lab",
                    "kind":"ssh",
                    "server_id":"homeboy-lab",
                    "workspace_root":"/home/user/Developer",
                    "concurrency_limit":4,
                    "artifact_policy":"copy"
                }"#,
                false,
            )
            .expect("enable runner capability");

            let runner = load("homeboy-lab").expect("load server runner");
            assert_eq!(runner.id, "homeboy-lab");
            assert_eq!(runner.kind, RunnerKind::Ssh);
            assert_eq!(runner.server_id.as_deref(), Some("homeboy-lab"));
            assert_eq!(
                runner.workspace_root.as_deref(),
                Some("/home/user/Developer")
            );
            assert_eq!(runner.settings.concurrency_limit, Some(4));

            let stored_server = server::load("homeboy-lab").expect("load server");
            assert!(stored_server.runner.is_some());
        });
    }

    #[test]
    fn runner_load_keeps_exact_runner_id_first() {
        crate::test_support::with_isolated_home(|_| {
            create_ssh_runner("lab");
            create_ssh_runner("homeboy-lab");

            let runner = load("lab").expect("exact runner id wins over reserved alias");

            assert_eq!(runner.id, "lab");
        });
    }

    #[test]
    fn runner_load_resolves_lab_alias_to_single_ssh_runner() {
        crate::test_support::with_isolated_home(|_| {
            create_ssh_runner("homeboy-lab");

            let runner = load("lab").expect("lab alias resolves to only configured Lab runner");

            assert_eq!(runner.id, "homeboy-lab");
            assert_eq!(runner.kind, RunnerKind::Ssh);
        });
    }

    #[test]
    fn runner_load_resolves_lab_alias_to_configured_preferred_runner() {
        crate::test_support::with_isolated_home(|_| {
            create_ssh_runner("backup-lab");
            create_ssh_runner("homeboy-lab");
            defaults::save_config(&defaults::HomeboyConfig {
                lab: defaults::LabConfig {
                    preferred_runner: Some("homeboy-lab".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .expect("save preferred Lab runner");

            let runner = load("lab").expect("lab alias resolves to preferred Lab runner");

            assert_eq!(runner.id, "homeboy-lab");
            assert_eq!(runner.kind, RunnerKind::Ssh);
        });
    }

    #[test]
    fn runner_load_suggests_single_matching_runner() {
        crate::test_support::with_isolated_home(|_| {
            create_ssh_runner("homeboy-lab");

            let err = load("labx").expect_err("unknown runner id returns suggestions");

            assert_eq!(err.code.as_str(), "runner.not_found");
            let hints = error_hints(&err);
            assert!(hints.contains("homeboy-lab"));
            assert!(!hints.contains("Server not found"));
        });
    }

    #[test]
    fn runner_load_rejects_ambiguous_lab_alias_with_runner_list() {
        crate::test_support::with_isolated_home(|_| {
            create_ssh_runner("homeboy-lab");
            create_ssh_runner("backup-lab");

            let err = load("lab").expect_err("ambiguous Lab alias rejects");

            assert_eq!(err.code.as_str(), "runner.not_found");
            let hints = error_hints(&err);
            assert!(hints.contains("homeboy-lab"));
            assert!(hints.contains("backup-lab"));
        });
    }

    fn error_hints(err: &Error) -> String {
        err.hints
            .iter()
            .map(|hint| hint.message.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn runner_spec_preserves_server_runner_fields_and_effective_env() {
        let server_runner = ServerRunner {
            workspace_root: Some("/srv/homeboy".to_string()),
            settings: RunnerSettings {
                homeboy_path: Some("/usr/local/bin/homeboy".to_string()),
                daemon: true,
                concurrency_limit: Some(2),
                artifact_policy: Some("copy".to_string()),
                ..RunnerSettings::default()
            },
            env: HashMap::from([
                ("PATH".to_string(), "/runner/bin".to_string()),
                ("RUST_LOG".to_string(), "info".to_string()),
            ]),
            resources: HashMap::from([("cpu".to_string(), Value::from(4))]),
            security: server::RunnerSecurityConfig {
                secret_env: HashMap::from([(
                    "TOKEN".to_string(),
                    RunnerSecretEnvRef {
                        env: Some("TOKEN".to_string()),
                        file: None,
                        secret: None,
                    },
                )]),
                policy: RunnerPolicy {
                    allowed_commands: vec!["test".to_string()],
                    ..Default::default()
                },
            },
        };

        let spec = RunnerSpec::from(server_runner.clone());
        assert_eq!(spec.clone().into_server_runner(), server_runner);

        let runner = runner_from_spec("lab", spec.clone());
        assert_eq!(runner.id, "lab");
        assert_eq!(runner.kind, RunnerKind::Ssh);
        assert_eq!(runner.server_id.as_deref(), Some("lab"));
        assert_eq!(runner.workspace_root.as_deref(), Some("/srv/homeboy"));
        assert_eq!(runner.settings.concurrency_limit, Some(2));
        assert_eq!(runner.secret_env["TOKEN"].env.as_deref(), Some("TOKEN"));
        assert_eq!(runner.resources.get("cpu"), Some(&Value::from(4)));
        assert_eq!(runner.policy.allowed_commands, vec!["test"]);

        let env = spec.effective_env();
        // An SSH-shaped spec never synthesizes or prepends `PATH`: the runner
        // computes its own PATH from its own environment (#15158).
        assert_eq!(spec.kind, RunnerKind::Ssh);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/runner/bin"));
        assert_eq!(
            env.get("HOMEBOY_COMMAND").map(String::as_str),
            Some("/usr/local/bin/homeboy")
        );
        assert_eq!(env.get("RUST_LOG").map(String::as_str), Some("info"));
    }

    #[test]
    fn only_local_runner_effective_env_prepends_the_homeboy_binary_dir_to_path() {
        let homeboy_path = "/runner/ws/_homeboy_binaries/homeboy-main/target/release/homeboy";
        for (kind, expected_path) in [
            (
                RunnerKind::Local,
                Some("/runner/ws/_homeboy_binaries/homeboy-main/target/release:/usr/bin:/bin"),
            ),
            (RunnerKind::Ssh, None),
        ] {
            let env = HashMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
            let spec = RunnerSpec {
                kind: kind.clone(),
                settings: RunnerSettings {
                    homeboy_path: Some(homeboy_path.to_string()),
                    ..RunnerSettings::default()
                },
                env: if kind == RunnerKind::Local {
                    env
                } else {
                    HashMap::new()
                },
                ..Default::default()
            };

            let env = spec.effective_env();

            assert_eq!(env.get("PATH").map(String::as_str), expected_path);
            assert_eq!(
                env.get("HOMEBOY_COMMAND").map(String::as_str),
                Some(homeboy_path)
            );
        }
    }

    #[test]
    fn remote_runner_homeboy_path_allows_bare_homeboy_only_for_local_runners() {
        let runner = |id: &str, kind: RunnerKind| Runner {
            id: id.to_string(),
            kind,
            server_id: None,
            workspace_root: None,
            settings: RunnerSettings::default(),
            env: HashMap::new(),
            secret_env: HashMap::new(),
            resources: HashMap::new(),
            policy: RunnerPolicy::default(),
        };

        assert_eq!(
            remote_runner_homeboy_path(&runner("local", RunnerKind::Local), "test")
                .expect("local fallback"),
            "homeboy"
        );

        let err = remote_runner_homeboy_path(&runner("lab", RunnerKind::Ssh), "Lab offload")
            .expect_err("ssh runner without homeboy_path rejects");
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert_eq!(err.details["id"], Value::from("lab"));
        assert_eq!(err.details["field"], Value::from("homeboy_path"));
    }

    #[test]
    fn runner_settings_validation_rejects_zero_for_both_config_shapes() {
        crate::test_support::with_isolated_home(|_| {
            let local_err = create(
                r#"{"id":"lab-local","kind":"local","concurrency_limit":0}"#,
                false,
            )
            .expect_err("local runner rejects zero concurrency");
            assert_eq!(local_err.code.as_str(), "validation.invalid_argument");
            assert!(local_err.message.contains("concurrency_limit"));

            server::create(
                r#"{"id":"homeboy-lab","host":"192.168.86.63","user":"user"}"#,
                false,
            )
            .expect("create server");

            let ssh_err = create(
                r#"{"id":"homeboy-lab","kind":"ssh","concurrency_limit":0}"#,
                false,
            )
            .expect_err("server runner rejects zero concurrency");
            assert_eq!(ssh_err.code.as_str(), "validation.invalid_argument");
            assert!(ssh_err.message.contains("concurrency_limit"));
        });
    }

    #[test]
    fn runner_create_update_and_bulk_import_reject_printable_secret_env() {
        crate::test_support::with_isolated_home(|_| {
            let create_error = create(
                r#"{"id":"secret-local","kind":"local","env":{"PI_API_KEY":"secret-value"}}"#,
                false,
            )
            .expect_err("create must reject likely secret env");
            assert!(create_error.message.contains("secret_env.PI_API_KEY"));
            assert!(!create_error.message.contains("secret-value"));

            create(r#"{"id":"public-local","kind":"local"}"#, false).expect("create public runner");
            let update_error = merge(
                Some("public-local"),
                r#"{"env":{"SERVICE_TOKEN":"secret-value"}}"#,
                &[],
            )
            .expect_err("update must reject likely secret env");
            assert!(update_error.message.contains("SERVICE_TOKEN"));
            assert!(!update_error.message.contains("secret-value"));

            let imported = create(
                r#"[{"id":"bulk-secret","kind":"local","env":{"ACCESS_TOKEN":"secret-value"}}]"#,
                false,
            )
            .expect("bulk import returns summary");
            let CreateOutput::Bulk(summary) = imported else {
                panic!("expected bulk summary");
            };
            assert_eq!(summary.errors, 1);
            assert!(load("bulk-secret").is_err());

            server::create(
                r#"{"id":"server-lab","host":"example.test","user":"runner"}"#,
                false,
            )
            .expect("create server");
            let server_runner_error = create(
                r#"{"id":"server-lab","kind":"ssh","env":{"SERVICE_TOKEN":"secret-value"}}"#,
                false,
            )
            .expect_err("server-backed runner must reject likely secret env");
            assert!(server_runner_error.message.contains("SERVICE_TOKEN"));
            assert!(!server_runner_error.message.contains("secret-value"));
        });
    }

    #[test]
    fn config_save_enforces_runner_secret_env_invariant_and_allows_false_positive() {
        crate::test_support::with_isolated_home(|_| {
            let mut runner = Runner {
                id: "local".to_string(),
                kind: RunnerKind::Local,
                server_id: None,
                workspace_root: None,
                settings: RunnerSettings::default(),
                env: HashMap::from([("PI_API_KEY".to_string(), "secret-value".to_string())]),
                secret_env: HashMap::new(),
                resources: HashMap::new(),
                policy: RunnerPolicy::default(),
            };
            let error = config::save(&runner).expect_err("direct config write must validate");
            assert!(!error.message.contains("secret-value"));

            runner.env = HashMap::from([("MONKEY".to_string(), "public-value".to_string())]);
            config::save(&runner).expect("unrelated public name remains allowed");
        });
    }

    #[test]
    fn migration_plan_is_value_free_and_uses_generic_keychain_references() {
        let runner = Runner {
            id: "lab".to_string(),
            kind: RunnerKind::Local,
            server_id: None,
            workspace_root: None,
            settings: RunnerSettings::default(),
            env: HashMap::from([
                ("PI_API_KEY".to_string(), "secret-value".to_string()),
                ("MONKEY".to_string(), "public-value".to_string()),
            ]),
            secret_env: HashMap::new(),
            resources: HashMap::new(),
            policy: RunnerPolicy::default(),
        };
        let plan = secret_env_migration_plan_for_runner(&runner);
        let rendered = serde_json::to_string(&plan).expect("serialize plan");
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].key, "PI_API_KEY");
        assert_eq!(plan.entries[0].secret, "runner/lab/PI_API_KEY");
        assert!(!rendered.contains("secret-value"));
        assert!(!rendered.contains("public-value"));
    }

    #[test]
    fn ssh_runner_create_requires_an_existing_server_with_the_same_id() {
        crate::test_support::with_isolated_home(|_| {
            server::create(
                r#"{"id":"homeboy-lab","host":"192.168.86.63","user":"user"}"#,
                false,
            )
            .expect("create server");

            let err = create(
                r#"{
                    "id":"lab",
                    "kind":"ssh",
                    "server_id":"homeboy-lab",
                    "workspace_root":"/home/user/Developer"
                }"#,
                false,
            )
            .expect_err("ssh runner cannot use a second ID");

            assert_eq!(err.code.as_str(), "validation.invalid_argument");
            assert!(err.message.contains("SSH runner IDs are server IDs"));

            let err = create(r#"{"id":"remote-lab","kind":"ssh"}"#, false)
                .expect_err("missing server rejects ssh runner");
            assert_eq!(err.code.as_str(), "server.not_found");
        });
    }

    #[test]
    fn runner_set_updates_fields() {
        crate::test_support::with_isolated_home(|_| {
            create(
                r#"{"id":"lab-local","kind":"local","workspace_root":"/tmp/a"}"#,
                false,
            )
            .expect("create runner");

            let result = merge(
                Some("lab-local"),
                r#"{"workspace_root":"/tmp/b","concurrency_limit":3}"#,
                &[],
            )
            .expect("merge runner");

            match result {
                MergeOutput::Single(result) => {
                    assert_eq!(result.id, "lab-local");
                    assert!(result
                        .updated_fields
                        .contains(&"workspace_root".to_string()));
                    assert!(result
                        .updated_fields
                        .contains(&"concurrency_limit".to_string()));
                }
                MergeOutput::Bulk(_) => panic!("expected single merge"),
            }

            let runner = load("lab-local").expect("load runner");
            assert_eq!(runner.workspace_root.as_deref(), Some("/tmp/b"));
            assert_eq!(runner.settings.concurrency_limit, Some(3));
        });
    }

    #[test]
    fn runner_set_replaces_and_clears_secret_env() {
        crate::test_support::with_isolated_home(|_| {
            server::create(
                r#"{"id":"lab-ssh","host":"example.test","user":"runner"}"#,
                false,
            )
            .expect("create server");

            for (id, kind) in [("lab-local", "local"), ("lab-ssh", "ssh")] {
                let spec = serde_json::json!({
                    "id": id,
                    "kind": kind,
                    "env": {"LOG_LEVEL": "debug"},
                    "secret_env": {"OLD_TOKEN": {"env": "OLD_TOKEN_SOURCE"}},
                });
                create(&spec.to_string(), false).expect("create runner with secret reference");

                let patch = r#"{"secret_env":{"NEW_TOKEN":{"env":"NEW_TOKEN_SOURCE"}}}"#;
                merge(Some(id), patch, &[]).expect("merge secret references");
                let runner = load(id).expect("reload merged runner");
                assert_eq!(runner.secret_env.len(), 2);

                let replace = ["secret_env".to_string()];
                merge(Some(id), patch, &replace).expect("replace secret references");
                let runner = load(id).expect("reload updated runner");
                assert_eq!(runner.secret_env.len(), 1);
                assert_eq!(
                    runner.secret_env["NEW_TOKEN"].env.as_deref(),
                    Some("NEW_TOKEN_SOURCE")
                );

                merge(Some(id), r#"{"secret_env":{}}"#, &replace).expect("clear secret references");
                let runner = load(id).expect("reload cleared runner");
                assert!(runner.secret_env.is_empty());
                assert_eq!(runner.env["LOG_LEVEL"], "debug");
            }
        });
    }

    #[test]
    fn runner_secret_env_refs_resolve_from_env_and_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let secret_file = temp.path().join("runner-token");
        std::fs::write(&secret_file, "dummy-file-secret\n").expect("write dummy secret");
        std::env::set_var("HOMEBOY_DUMMY_SECRET_REF", "dummy-env-secret");

        let resolved = resolve_runner_secret_env(&HashMap::from([
            (
                "FROM_ENV".to_string(),
                server::RunnerSecretEnvRef {
                    env: Some("HOMEBOY_DUMMY_SECRET_REF".to_string()),
                    file: None,
                    secret: None,
                },
            ),
            (
                "FROM_FILE".to_string(),
                server::RunnerSecretEnvRef {
                    env: None,
                    file: Some(secret_file.display().to_string()),
                    secret: None,
                },
            ),
        ]))
        .expect("resolve secret refs");

        assert_eq!(
            resolved.get("FROM_ENV").map(String::as_str),
            Some("dummy-env-secret")
        );
        assert_eq!(
            resolved.get("FROM_FILE").map(String::as_str),
            Some("dummy-file-secret")
        );
        std::env::remove_var("HOMEBOY_DUMMY_SECRET_REF");
    }

    #[test]
    fn runner_secret_env_refs_resolve_from_configured_homeboy_secret() {
        crate::test_support::with_isolated_home(|_| {
            homeboy_agents::agent_task_secrets::set_config_secret(
                "HOMEBOY_DUMMY_CONFIGURED_SECRET",
                "dummy-configured-secret",
            )
            .expect("configure secret");

            let resolved = resolve_runner_secret_env(&HashMap::from([(
                "FROM_SECRET".to_string(),
                server::RunnerSecretEnvRef {
                    env: None,
                    file: None,
                    secret: Some("HOMEBOY_DUMMY_CONFIGURED_SECRET".to_string()),
                },
            )]))
            .expect("resolve configured secret ref");

            assert_eq!(
                resolved.get("FROM_SECRET").map(String::as_str),
                Some("dummy-configured-secret")
            );
        });
    }

    #[test]
    fn runner_secret_env_refs_reject_multiple_sources() {
        let err = resolve_runner_secret_env(&HashMap::from([(
            "INVALID".to_string(),
            server::RunnerSecretEnvRef {
                env: Some("HOMEBOY_DUMMY_SECRET_REF".to_string()),
                file: None,
                secret: Some("HOMEBOY_DUMMY_CONFIGURED_SECRET".to_string()),
            },
        )]))
        .expect_err("multiple sources rejected");

        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("exactly one"));
    }

    #[test]
    fn default_lab_runner_selection_prefers_ready_capacity_and_known_state() {
        let candidate = |id: &str, connected: bool, edit: fn(&mut DefaultLabRunnerCandidate)| {
            let mut candidate = default_lab_candidate(id, connected);
            edit(&mut candidate);
            candidate
        };
        let unchanged: fn(&mut DefaultLabRunnerCandidate) = |_| {};
        let cases: Vec<(
            &str,
            Option<&str>,
            Vec<DefaultLabRunnerCandidate>,
            Option<&str>,
        )> = vec![
            (
                "configured connected runner",
                Some("lab-b"),
                vec![
                    candidate("lab-a", true, unchanged),
                    candidate("lab-b", true, unchanged),
                ],
                Some("lab-b"),
            ),
            (
                "connected runner when unconfigured",
                None,
                vec![
                    candidate("lab-a", false, unchanged),
                    candidate("lab-b", true, unchanged),
                ],
                Some("lab-b"),
            ),
            (
                "single disconnected runner",
                None,
                vec![candidate("lab-a", false, unchanged)],
                Some("lab-a"),
            ),
            (
                "available disconnected preferred runner",
                Some("lab-a"),
                vec![candidate("lab-a", false, unchanged)],
                Some("lab-a"),
            ),
            (
                "busy preferred runner is not pinned",
                Some("lab-a"),
                vec![
                    candidate("lab-a", true, |c| c.active_jobs = 4),
                    candidate("lab-b", true, unchanged),
                ],
                Some("lab-b"),
            ),
            (
                "runner at capacity is excluded",
                None,
                vec![candidate("lab-a", true, |c| {
                    c.capacity = Some(1);
                    c.active_jobs = 1;
                })],
                None,
            ),
            (
                "preferred runner with unknown jobs is not pinned",
                Some("lab-a"),
                vec![
                    candidate("lab-a", true, |c| c.active_jobs_available = false),
                    candidate("lab-b", true, unchanged),
                ],
                Some("lab-b"),
            ),
            (
                "missing preferred runner falls back",
                Some("lab-missing"),
                vec![candidate("lab-b", true, unchanged)],
                Some("lab-b"),
            ),
            (
                "ineligible preferred runner is rejected",
                Some("lab-a"),
                vec![
                    candidate("lab-a", true, |c| c.capabilities_ready = false),
                    candidate("lab-b", true, unchanged),
                ],
                Some("lab-b"),
            ),
            (
                "stale daemon runner is skipped",
                None,
                vec![
                    candidate("lab-a", true, |c| c.stale_daemon = true),
                    candidate("lab-b", true, unchanged),
                ],
                Some("lab-b"),
            ),
            (
                "equally ready runners select deterministically",
                None,
                vec![
                    candidate("lab-b", true, unchanged),
                    candidate("lab-a", true, unchanged),
                ],
                Some("lab-a"),
            ),
            (
                "less busy ready runner wins",
                None,
                vec![
                    candidate("lab-a", true, |c| c.active_jobs = 3),
                    candidate("lab-b", true, unchanged),
                ],
                Some("lab-b"),
            ),
            (
                "known active-job state wins",
                None,
                vec![
                    candidate("lab-a", true, |c| c.active_jobs_available = false),
                    candidate("lab-b", true, unchanged),
                ],
                Some("lab-b"),
            ),
        ];

        for (name, preferred, candidates, expected) in cases {
            assert_eq!(
                resolve_default_lab_runner_from_candidates(preferred, candidates).as_deref(),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn runner_availability_blocks_on_hard_reasons_and_treats_a_failed_job_poll_as_soft() {
        use RunnerActiveJobState::{Available, Unavailable};
        // (connected, active jobs, job poll, capacity, reasons, capacity exhausted)
        let cases: [(
            bool,
            usize,
            RunnerActiveJobState,
            Option<usize>,
            &[&str],
            bool,
        ); 6] = [
            (true, 0, Available, Some(8), &[], false),
            // A transient /jobs poll failure must not block a connected,
            // under-capacity runner.
            (true, 0, Unavailable, Some(8), &[], false),
            (true, 8, Available, Some(8), &["capacity_reached"], true),
            (true, 1, Available, None, &["capacity_unknown"], false),
            (
                false,
                0,
                Unavailable,
                Some(8),
                &["not_connected", "active_jobs_unavailable"],
                false,
            ),
            // Substrate failures are not queueable capacity.
            (
                false,
                1,
                Unavailable,
                Some(1),
                &[
                    "not_connected",
                    "capacity_reached",
                    "active_jobs_unavailable",
                ],
                false,
            ),
        ];

        for (connected, jobs, poll, capacity, reasons, exhausted) in cases {
            let availability = RunnerAvailability::from_status_parts(
                "homeboy-lab",
                connected,
                false,
                jobs,
                &poll,
                capacity,
            );
            let label = format!("connected={connected} jobs={jobs} poll={poll:?} cap={capacity:?}");
            assert_eq!(availability.reasons, reasons, "{label}");
            assert_eq!(availability.accepts_jobs, reasons.is_empty(), "{label}");
            assert_eq!(availability.is_capacity_exhausted(), exhausted, "{label}");
        }
    }
}
