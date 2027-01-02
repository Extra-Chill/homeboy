//! Durable controller-job contract for Lab staging and final dispatch.
//!
//! Detached Lab routing constructs this job after the agent-task attempt exists
//! and before workspace staging begins.

use homeboy_engine_primitives::content_hash;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use homeboy_core::daemon::controller_job_driver::{
    self, ControllerJobDriver, ControllerJobHandle, ControllerJobPublicError,
};
use homeboy_core::engine::canonical_json::canonical_json_bytes;
use homeboy_core::lab_contract::LabWorkspaceModePolicy;
use homeboy_core::runner_execution_envelope::PathMaterializationPlan;
use homeboy_core::{Error, Result};

use crate::direct_lab_handoff::DirectLabHandoffEnvelope;
use crate::runner_staging_operation::{
    ControllerWorkspaceMaterialization, RemoteRunnerStagingEnvelope,
    RunnerMaterializationAuthority, SealedSourceAuthority, SourceArtifactTransfer,
};
use crate::{LabOffloadCommand, LabOffloadRequest};

pub const LAB_STAGING_DISPATCH_JOB_TYPE: &str = "lab.staging-dispatch";
pub const LAB_STAGING_DISPATCH_VERSION: u32 = 1;
pub const LAB_STAGING_DISPATCH_SCHEMA: &str = "homeboy/lab-staging-dispatch/v1";
pub const LAB_STAGING_CHECKPOINT_SCHEMA: &str = "homeboy/lab-staging-dispatch-checkpoint/v1";
pub const LAB_STAGING_RECIPE_SCHEMA: &str = "homeboy/lab-staging-recipe/v1";
pub const LAB_STAGING_RECIPE_ATTACHMENT_KIND: &str = "lab-staging-recipe";
pub const GENERIC_LAB_REPLAY_SCHEMA: &str = "homeboy/generic-lab-command-replay/v1";
const DURABLE_LAB_WORKSPACE_STAGE_ATTACHMENT_KIND: &str = "durable-lab-workspace-stage";
const DURABLE_LAB_RUNTIME_STAGE_ATTACHMENT_KIND: &str = "durable-lab-runtime-stage";
const DURABLE_LAB_HYDRATION_STAGE_ATTACHMENT_KIND: &str = "durable-lab-hydration-stage";
const DURABLE_LAB_DISPATCH_RECEIPT_ATTACHMENT_KIND: &str = "durable-lab-dispatch-receipt";
const DURABLE_LAB_TERMINAL_RECEIPT_ATTACHMENT_KIND: &str = "durable-lab-terminal-receipt";
const DEFERRED_RUNNER_STAGING_RECEIPT_ATTACHMENT_KIND: &str = "deferred-runner-staging-receipt";
const CONTROLLER_SUBMISSION_ATTEMPTS: usize = 3;

/// The source tree to transfer and, for a scoped review, the command's path within it.
#[derive(Debug, Serialize, Deserialize)]
pub struct LabStagingSource {
    pub canonical_root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_subdirectory: Option<PathBuf>,
}

impl LabStagingSource {
    pub fn resolve(command: &LabOffloadCommand, path: &Path) -> Result<Self> {
        let path = homeboy_core::paths::absolute_local_path(path)?;
        // Review hydration projects dependency paths relative to the repository.
        // Stage that same tree, even if the component was selected without --path.
        let scope = matches!(command.hot_label.as_str(), "review lint" | "review test")
            .then(|| {
                let scope = path.canonicalize().ok()?;
                let root = homeboy_core::git::repo_root(&scope)?.canonicalize().ok()?;
                let subdirectory = scope.strip_prefix(&root).ok()?.to_path_buf();
                (!subdirectory.as_os_str().is_empty()).then_some((root, subdirectory))
            })
            .flatten();
        Ok(match scope {
            Some((canonical_root, subdirectory)) => Self {
                canonical_root,
                review_subdirectory: Some(subdirectory),
            },
            None => Self {
                canonical_root: path,
                review_subdirectory: None,
            },
        })
    }

    pub(crate) fn from_request(
        request: &LabOffloadRequest<'_>,
        command: &LabOffloadCommand,
        path: Option<&Path>,
    ) -> Result<Option<Self>> {
        // Generic admission already resolved the tree in order to attest its
        // content. Replay uses that same scope, never a fresh Git lookup.
        if let Some(source) = request
            .durable_agent_task_plan
            .and_then(|plan| plan.metadata.get("generic_lab_command_replay"))
            .filter(|replay| replay["schema"] == GENERIC_LAB_REPLAY_SCHEMA)
            .and_then(|replay| replay.get("materialization"))
        {
            let source: Self = serde_json::from_value(source.clone()).map_err(|error| {
                Error::validation_invalid_json(
                    error,
                    Some("Lab replay staging source".to_string()),
                    None,
                )
            })?;
            if let Some(subdirectory) = &source.review_subdirectory {
                validate_review_subdirectory(subdirectory)?;
            }
            return Ok(Some(source));
        }
        path.map(|path| Self::resolve(command, path)).transpose()
    }
}

pub(crate) fn validate_review_subdirectory(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return Err(Error::validation_invalid_argument(
            "review_subdirectory",
            "Lab review scope must be a nonempty relative path within the staged workspace",
            Some(path.display().to_string()),
            None,
        ));
    }
    Ok(())
}

/// Immutable pre-staging input stored privately against an agent-task attempt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LabStagingRecipe {
    pub schema: String,
    pub run_id: String,
    pub runner_id: String,
    /// The exact controller routing decision. Recipes without this field are
    /// pre-#10941 and must be recreated rather than silently re-routed.
    pub placement_decision: homeboy_lab_contract::ExecutionPlacementDecision,
    /// Immutable Homeboy build selected by the controller for this handoff.
    pub required_homeboy_build_identity: String,
    #[serde(default = "default_lab_staging_tunnel_mode")]
    pub tunnel_mode: crate::RunnerTunnelMode,
    pub command: LabOffloadCommand,
    pub normalized_args: Vec<String>,
    pub placement: homeboy_lab_contract::Placement,
    pub allow_local_fallback: bool,
    pub allow_dirty_lab_workspace: bool,
    pub skip_deps_hydration: bool,
    #[serde(default)]
    pub delete_workspace_on_failure: bool,
    pub capture_patch: bool,
    pub mutation_flag: Option<String>,
    pub detach_after_handoff: bool,
    pub output_file_requested: bool,
    /// The initiating CLI emitted the durable run id before controller-job
    /// creation when a local output was requested.
    pub local_output_run_id_emitted: bool,
    pub read_only_polling: bool,
    pub require_controller_git_bundle: bool,
    pub source_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_subdirectory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_source_snapshot_identity: Option<String>,
    pub verified_cook_baseline: Option<Value>,
    /// Public override values only. Declared secret names are removed before
    /// this recipe reaches the private attachment store.
    pub job_override_env: HashMap<String, String>,
    pub secret_env_names: Vec<String>,
    pub workspace_root: Option<String>,
}

impl LabStagingRecipe {
    pub fn from_request(
        run_id: impl Into<String>,
        runner_id: impl Into<String>,
        request: &LabOffloadRequest<'_>,
    ) -> Result<Self> {
        Self::from_request_with_transport(
            run_id,
            runner_id,
            crate::RunnerTunnelMode::DirectSsh,
            request,
            false,
        )
    }

    fn from_request_with_transport(
        run_id: impl Into<String>,
        runner_id: impl Into<String>,
        tunnel_mode: crate::RunnerTunnelMode,
        request: &LabOffloadRequest<'_>,
        local_output_run_id_emitted: bool,
    ) -> Result<Self> {
        let command = request.command.as_ref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "command",
                "Lab staging requires a resolved portable Lab command",
                None,
                None,
            )
        })?;
        let secret_env_names = request.job_overrides.secret_env_names.clone();
        if secret_env_names
            .iter()
            .any(|name| request.job_overrides.env.contains_key(name))
        {
            return Err(Error::validation_invalid_argument(
                "secret_env_names",
                "Lab staging declared secret identities cannot carry inline values",
                None,
                None,
            ));
        }
        let mut job_override_env = request.job_overrides.env.clone();
        for name in &secret_env_names {
            job_override_env.remove(name);
        }
        let source = LabStagingSource::from_request(request, command, request.source_path)?;
        let mut normalized_args = request.normalized_args.to_vec();
        if request.durable_agent_task_plan.is_some_and(|plan| {
            plan.metadata["generic_lab_command_replay"]["schema"] == GENERIC_LAB_REPLAY_SCHEMA
        }) {
            // The controller's durable wrapper owns notification. Do not ask
            // the inner command to resolve or deliver the same explicit route.
            let mut args = request.normalized_args.iter();
            normalized_args.clear();
            while let Some(arg) = args.next() {
                if arg == "--" {
                    normalized_args.push(arg.clone());
                    normalized_args.extend(args.cloned());
                    break;
                }
                let flag = arg.split('=').next().unwrap_or(arg);
                if matches!(flag, "--notification-transport" | "--notification-route") {
                    if flag == arg {
                        args.next();
                    }
                } else {
                    normalized_args.push(arg.clone());
                }
            }
        }
        let recipe = Self {
            schema: LAB_STAGING_RECIPE_SCHEMA.to_string(),
            run_id: run_id.into(),
            runner_id: runner_id.into(),
            placement_decision: request.placement_decision.clone(),
            required_homeboy_build_identity: homeboy_product_identity::build_identity().display,
            tunnel_mode,
            command: command.clone(),
            normalized_args,
            placement: request.placement_decision.requested,
            allow_local_fallback: request.placement_decision.fallback.local_allowed,
            allow_dirty_lab_workspace: request.allow_dirty_lab_workspace,
            skip_deps_hydration: request.skip_deps_hydration,
            delete_workspace_on_failure: request.delete_workspace_on_failure,
            capture_patch: request.capture_patch,
            mutation_flag: request.mutation_flag.map(str::to_string),
            detach_after_handoff: request.detach_after_handoff,
            output_file_requested: request.output_file_requested,
            local_output_run_id_emitted: !request.output_file_requested
                || local_output_run_id_emitted,
            read_only_polling: request.read_only_polling,
            require_controller_git_bundle: request.require_controller_git_bundle,
            review_subdirectory: source
                .as_ref()
                .and_then(|source| source.review_subdirectory.clone()),
            source_path: source.map(|source| source.canonical_root),
            expected_source_snapshot_identity: request
                .expected_source_snapshot_identity
                .map(str::to_string),
            verified_cook_baseline: request.verified_cook_baseline.cloned(),
            job_override_env,
            secret_env_names,
            workspace_root: request.job_overrides.workspace_root.clone(),
        };
        recipe.validate()?;
        Ok(recipe)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.validate_with_source_requirement(true)
    }

    /// Validates the portable portion of a recipe after a sealed remote staging
    /// operation has replaced the controller-local source path with its own
    /// materialization authority.
    pub(crate) fn validate_for_runner_staging(&self) -> Result<()> {
        self.validate_with_source_requirement(false)
    }

    fn validate_with_source_requirement(&self, require_source_path: bool) -> Result<()> {
        // Each staging requirement fails under its own name. A caller that
        // supplies a non-portable command and a caller that omits the
        // controller source path have different next actions, so one shared
        // message reciting the whole contract is not a usable report.
        if self.schema != LAB_STAGING_RECIPE_SCHEMA {
            return Err(Error::validation_invalid_argument(
                "lab_staging_recipe.schema",
                format!(
                    "Lab staging requires schema `{LAB_STAGING_RECIPE_SCHEMA}`, but this recipe declares `{}`",
                    self.schema
                ),
                Some(self.schema.clone()),
                None,
            ));
        }
        if self.run_id.trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "lab_staging_recipe.run_id",
                "Lab staging requires a bound durable run identity",
                None,
                None,
            ));
        }
        if self.runner_id.trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "lab_staging_recipe.runner_id",
                "Lab staging requires a bound runner identity",
                Some(self.run_id.clone()),
                None,
            ));
        }
        if !self.command.portable {
            return Err(Error::validation_invalid_argument(
                "lab_staging_recipe.command",
                format!(
                    "Lab staging requires a portable command, but `{}` is resolved as local-only",
                    self.command.hot_label
                ),
                Some(self.run_id.clone()),
                None,
            ));
        }
        if self.normalized_args.is_empty() {
            return Err(Error::validation_invalid_argument(
                "lab_staging_recipe.normalized_args",
                "Lab staging requires portable argv, but this recipe normalized to an empty argument list",
                Some(self.run_id.clone()),
                None,
            ));
        }
        if require_source_path && self.source_path.is_none() {
            return Err(Error::validation_invalid_argument(
                "lab_staging_recipe.source_path",
                "Lab staging requires a controller source path when controller materialization is selected",
                Some(self.run_id.clone()),
                None,
            ));
        }
        // A relative source path would resolve against the staging daemon's
        // working directory instead of the checkout the operator named, making
        // every later Git evidence read run in the wrong directory (#16166).
        if let Some(source_path) = self
            .source_path
            .as_deref()
            .filter(|path| !path.is_absolute())
        {
            return Err(Error::validation_invalid_argument(
                "lab_staging_recipe.source_path",
                format!(
                    "Lab staging requires an absolute controller source path, but this recipe recorded `{}`, which would resolve against the staging daemon's working directory instead of the operator's checkout",
                    source_path.display()
                ),
                Some(self.run_id.clone()),
                Some(vec![
                    "Re-run the command; the controller resolves --path/--cwd to an absolute checkout before staging.".to_string(),
                ]),
            ));
        }
        if let Some(subdirectory) = &self.review_subdirectory {
            validate_review_subdirectory(subdirectory)?;
        }
        if self.output_file_requested && !self.local_output_run_id_emitted {
            return Err(Error::validation_invalid_argument(
                "local_output_run_id_emitted",
                "Lab staging requires the initiating CLI to emit the durable run id before controller-job creation when local output was requested",
                None,
                None,
            ));
        }
        if self
            .placement_decision
            .runner
            .as_ref()
            .map(|runner| runner.runner_id.as_str())
            != Some(self.runner_id.as_str())
        {
            return Err(Error::validation_invalid_argument(
                "execution_placement_decision",
                "Lab staging recipe runner does not match its canonical placement decision",
                Some(self.run_id.clone()),
                None,
            ));
        }
        let mut names = self.secret_env_names.clone();
        names.sort();
        names.dedup();
        if names != self.secret_env_names
            || names.iter().any(|name| {
                name.is_empty()
                    || !name.bytes().all(|byte| {
                        byte == b'_' || byte.is_ascii_uppercase() || byte.is_ascii_digit()
                    })
            })
            || names
                .iter()
                .any(|name| self.job_override_env.contains_key(name))
        {
            return Err(Error::validation_invalid_argument(
                "secret_env_names",
                "Lab staging secret identities must be unique environment names and cannot carry inline values",
                None,
                None,
            ));
        }
        Ok(())
    }
}

/// The four identities that determine whether a handoff can execute safely.
/// This is persisted with the workspace receipt so recovery evidence names the
/// requested capability as well as the binary that actually ran the command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LabHandoffHomeboyIdentity {
    /// Absent only on handoff evidence persisted before controller provenance
    /// became part of the durable protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    controller_build_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_allowed_stable: Option<String>,
    requested_build_identity: String,
    configured_command_build_identity: String,
    /// The daemon (session) build identity is advisory pre-dispatch evidence and
    /// is legitimately absent when a controller-owned handoff runs before any
    /// daemon has attached. Admission authority rests on the command binary
    /// identity; an unreported daemon does not block the handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon_build_identity: Option<String>,
    /// This is populated only when the command execution itself reports it.
    /// Session and configured-binary identities are pre-dispatch evidence.
    executed_command_build_identity: Option<String>,
    #[serde(default)]
    compatibility: RuntimeSetCompatibility,
}

/// Compatibility is declared by the durable handoff protocol, rather than
/// inferred from a product name or a particular runner implementation.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RuntimeSetCompatibility {
    /// A record persisted before runtime-set compatibility was declared.
    #[default]
    UnknownLegacy,
    Exact,
    ContractCompatible,
}

#[derive(Debug, Clone, Copy)]
struct RuntimeSetPolicy {
    enforce_latest_stable: bool,
    controller_is_source_build: bool,
    allow_convergence: bool,
}

enum RuntimeSetAdmission {
    /// The payload records which compatibility level admitted the runtime set.
    /// Production branches on admission; receipts retain the compatibility level.
    #[allow(
        dead_code,
        reason = "Compatibility level is asserted by tests; production branches on the variant only."
    )]
    Ready(RuntimeSetCompatibility),
    Converge,
    RefuseControllerUpgrade,
    RefuseRuntime,
}

/// Execution evidence is appended only after runner admission. The current
/// runtime reports the configured command provenance, not a child-process
/// measurement, so `executed_command_build_identity` remains null.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct LabHandoffExecutionEvidence {
    runner_job_id: String,
    execution_record_id: String,
    command_build_identity: Option<String>,
}

fn runtime_set_compatibility(requested: &str, daemon: Option<&str>) -> RuntimeSetCompatibility {
    let Some(daemon) = daemon else {
        return RuntimeSetCompatibility::Exact;
    };
    if homeboy_core::build_identity::same_build(requested, daemon) {
        return RuntimeSetCompatibility::Exact;
    }
    RuntimeSetCompatibility::ContractCompatible
}

fn runtime_set_admission(
    controller: &str,
    latest_allowed_stable: Option<&homeboy_upgrade::upgrade::update_check::AllowedStableRuntime>,
    requested: &str,
    configured: Option<&str>,
    daemon: Option<&str>,
    policy: RuntimeSetPolicy,
) -> RuntimeSetAdmission {
    // A source checkout is intentionally governed by its immutable requested
    // revision, not a registry's latest stable release.
    if policy.enforce_latest_stable
        && !policy.controller_is_source_build
        && latest_allowed_stable.is_some_and(|latest| {
            homeboy_core::build_identity::is_newer(&latest.version, controller)
                && latest.compatibility.as_ref().is_some_and(|required| {
                    !required.compatible_with(
                        &homeboy_upgrade::upgrade::update_check::current_runtime_compatibility(),
                    )
                })
        })
    {
        return RuntimeSetAdmission::RefuseControllerUpgrade;
    }
    let compatibility = runtime_set_compatibility(requested, daemon);
    let command_matches = configured
        .is_some_and(|identity| homeboy_core::build_identity::same_build(requested, identity));
    if command_matches {
        return RuntimeSetAdmission::Ready(compatibility);
    }
    if policy.allow_convergence {
        RuntimeSetAdmission::Converge
    } else {
        RuntimeSetAdmission::RefuseRuntime
    }
}

fn handoff_build_reference(identity: &str) -> String {
    let identity = homeboy_core::build_identity::canonical(identity);
    format!("v{}", identity.split('+').next().unwrap_or(identity))
}

fn immutable_handoff_recovery_action(
    runner_id: &str,
    requested: &str,
) -> homeboy_agents::agent_task_lifecycle::AgentTaskLabRuntimeRecovery {
    let reference = handoff_build_reference(requested);
    homeboy_agents::agent_task_lifecycle::AgentTaskLabRuntimeRecovery::refresh_homeboy(
        runner_id, requested, reference,
    )
}

fn handoff_identity_error(
    runner_id: &str,
    requested: &str,
    configured: Option<&str>,
    daemon: Option<&str>,
) -> Error {
    let recovery_action = immutable_handoff_recovery_action(runner_id, requested);
    let recovery = recovery_action.command();
    let mut error = Error::validation_invalid_argument(
        "runner",
        format!(
            "Lab handoff refused runner `{runner_id}` before workspace materialization because required Homeboy build `{requested}` does not match the selected runner command identity `{}` or active daemon identity `{}`",
            configured.unwrap_or("unavailable"),
            daemon.unwrap_or("unavailable"),
        ),
        Some(runner_id.to_string()),
        Some(vec![recovery.clone()]),
    );
    error.details["homeboy_handoff_identity"] = json!({
        "requested_build_identity": requested,
        "configured_command_build_identity": configured,
        "daemon_build_identity": daemon,
        "executed_command_build_identity": serde_json::Value::Null,
        "recovery_command": recovery,
        "preserved_invocation": preserved_invocation(),
    });
    error.details["lab_handoff_runtime_recovery"] =
        serde_json::to_value(recovery_action).expect("Lab runtime recovery serializes");
    error
}

fn preserved_invocation() -> String {
    std::env::args()
        .map(|arg| homeboy_core::error::posix_quote_arg(&arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn controller_runtime_set_error(
    runner_id: &str,
    controller: &str,
    latest_allowed_stable: &str,
) -> Error {
    let recovery = controller_homeboy_upgrade_command();
    let mut error = Error::validation_invalid_argument(
        "runtime_set",
        format!(
            "Durable orchestration refused before dispatch because installed controller `{controller}` is behind latest allowed stable `{latest_allowed_stable}`"
        ),
        Some(runner_id.to_string()),
        Some(vec![recovery.clone()]),
    );
    error.details["runtime_set"] = json!({
        "controller": controller,
        "latest_allowed_stable": latest_allowed_stable,
        "requested_runtime": controller,
        "daemon_runtime": serde_json::Value::Null,
        "executed_job_runtime": serde_json::Value::Null,
        "recovery_command": recovery,
        "preserved_invocation": preserved_invocation(),
    });
    error
}

fn controller_homeboy_upgrade_command() -> String {
    // Keep source-built controllers on their explicit source workflow.
    crate::lab::offload::metadata::controller_homeboy_recovery_command()
}

fn handoff_execution_evidence(
    output: &crate::RunnerExecOutput,
    runner_job_id: &str,
) -> Option<LabHandoffExecutionEvidence> {
    let record = output.execution_record.as_ref()?;
    handoff_execution_evidence_from_record(record, runner_job_id)
}

fn handoff_execution_evidence_from_record(
    record: &homeboy_core::runner_execution_envelope::RunnerExecutionRecord,
    runner_job_id: &str,
) -> Option<LabHandoffExecutionEvidence> {
    if record.job_id.as_deref() != Some(runner_job_id) {
        return None;
    }
    Some(LabHandoffExecutionEvidence {
        runner_job_id: runner_job_id.to_string(),
        execution_record_id: record.execution_id.clone(),
        command_build_identity: record
            .orchestration_provenance
            .as_ref()
            .and_then(|provenance| provenance.runner_command_binary.build_identity.clone()),
    })
}

fn automatic_handoff_convergence_allowed(runner: &crate::Runner) -> bool {
    runner.policy.allow_homeboy_convergence == Some(true)
}

fn handoff_refresh_options(
    runner_id: String,
    mode: crate::HomeboyBinaryRefreshMode,
    requested: &str,
) -> crate::HomeboyBinaryRefreshOptions {
    crate::HomeboyBinaryRefreshOptions {
        runner_id,
        mode,
        git_ref: Some(handoff_build_reference(requested)),
        // Automatic recovery must preserve #9088's monotonic upgrade contract.
        allow_downgrade: false,
        dry_run: false,
    }
}

enum HandoffConvergenceAction {
    Ready,
    Refresh(crate::HomeboyBinaryRefreshMode),
    Refuse,
}

pub(crate) struct ConvergedLabHandoffRuntime {
    pub(crate) runner: crate::Runner,
    pub(crate) status: crate::RunnerStatusReport,
    pub(crate) homeboy_path: String,
    pub(crate) configured_build_identity: Option<String>,
}

fn handoff_convergence_action(
    runner: &crate::Runner,
    status: &crate::RunnerStatusReport,
    requested: &str,
    configured: Option<&str>,
    daemon: Option<&str>,
    command: &str,
) -> HandoffConvergenceAction {
    match runtime_set_admission(
        requested,
        None,
        requested,
        configured,
        daemon,
        RuntimeSetPolicy {
            enforce_latest_stable: false,
            controller_is_source_build: true,
            allow_convergence: automatic_handoff_convergence_allowed(runner)
                && status.active_job_state == crate::RunnerActiveJobState::Available
                && status.rotation_evidence_is_unambiguous()
                && status
                    .session
                    .as_ref()
                    .is_some_and(|session| session.mode == crate::RunnerTunnelMode::DirectSsh),
        },
    ) {
        RuntimeSetAdmission::Ready(_) => HandoffConvergenceAction::Ready,
        RuntimeSetAdmission::RefuseControllerUpgrade | RuntimeSetAdmission::RefuseRuntime => {
            HandoffConvergenceAction::Refuse
        }
        RuntimeSetAdmission::Converge => HandoffConvergenceAction::Refresh(
            if configured.is_some_and(|identity| {
                matches!(
                    runtime_set_compatibility(requested, Some(identity)),
                    RuntimeSetCompatibility::Exact
                )
            }) {
                crate::HomeboyBinaryRefreshMode::Select {
                    binary_path: command.to_string(),
                }
            } else {
                crate::HomeboyBinaryRefreshMode::Materialize
            },
        ),
    }
}

/// Converge the runner control plane before provider or workspace work. Refresh
/// output is insufficient evidence, so the next loop iteration re-reads both
/// the daemon and configured job-binary identities.
pub(crate) fn converge_lab_handoff_runtime(
    runner_id: &str,
    tunnel_mode: crate::RunnerTunnelMode,
    requested: &str,
) -> Result<ConvergedLabHandoffRuntime> {
    let controller = homeboy_product_identity::build_identity();
    let latest_allowed_stable = homeboy_upgrade::upgrade::update_check::latest_allowed_stable();
    let controller_is_source_build = std::env::current_exe().ok().is_some_and(|path| {
        path.ancestors()
            .any(|ancestor| ancestor.join("Cargo.toml").is_file())
    });
    match runtime_set_admission(
        &controller.display,
        latest_allowed_stable.as_ref(),
        requested,
        None,
        None,
        RuntimeSetPolicy {
            enforce_latest_stable: true,
            controller_is_source_build,
            allow_convergence: false,
        },
    ) {
        RuntimeSetAdmission::RefuseControllerUpgrade => {
            return Err(controller_runtime_set_error(
                runner_id,
                &controller.display,
                &latest_allowed_stable
                    .as_ref()
                    .expect("checked stable")
                    .version,
            ))
        }
        RuntimeSetAdmission::Ready(_)
        | RuntimeSetAdmission::Converge
        | RuntimeSetAdmission::RefuseRuntime => {}
    }
    let mut refreshes = 0;
    loop {
        let runner = crate::load(runner_id)?;
        let command = crate::remote_runner_homeboy_path(&runner, "Lab handoff convergence")?;
        let status = crate::status_for_admission(runner_id)?;
        let session = status
            .session
            .as_ref()
            .ok_or_else(|| handoff_identity_error(runner_id, requested, None, None))?;
        if session.mode != tunnel_mode {
            return Err(Error::validation_invalid_argument(
                "runner",
                format!(
                    "Lab handoff requires `{}` transport, but runner `{runner_id}` is connected through `{}`",
                    tunnel_mode.metadata_value(),
                    session.mode.metadata_value(),
                ),
                Some(runner_id.to_string()),
                None,
            ));
        }
        // Status already probed the configured job binary; probe only if that failed.
        let configured = match &status.configured_job_binary_build_identity {
            Some(identity) => Some(identity.clone()),
            None => crate::configured_runner_homeboy_build_identity(&runner, command)?,
        };
        let daemon = session.homeboy_build_identity.clone();
        // Build drift is not a convergence requirement. The same public Lab
        // contract decision governs new work and durable handoff replay.
        let admission = crate::lab::offload::metadata::direct_runner_capability_admission(
            &runner, &status, command,
        )?;
        let require_exact =
            crate::lab::offload::metadata::require_exact_runner_version(&runner.settings);
        if crate::lab::offload::metadata::capability_admission_has_blocking_drift(
            &admission,
            require_exact,
        ) {
            return Err(crate::lab::offload::metadata::capability_admission_error(
                runner_id,
                &admission,
                require_exact,
            ));
        }
        if status.admission_blocking_stale_daemon().is_none() && status.daemon_fresh() {
            return Ok(ConvergedLabHandoffRuntime {
                homeboy_path: command.to_string(),
                runner,
                status,
                configured_build_identity: configured,
            });
        }
        match handoff_convergence_action(
            &runner,
            &status,
            requested,
            configured.as_deref(),
            daemon.as_deref(),
            command,
        ) {
            HandoffConvergenceAction::Ready => {
                let homeboy_path = command.to_string();
                return Ok(ConvergedLabHandoffRuntime {
                    runner,
                    status,
                    homeboy_path,
                    configured_build_identity: configured,
                });
            }
            HandoffConvergenceAction::Refresh(mode) if refreshes < 2 => {
                refreshes += 1;
                let (report, exit_code) = crate::refresh_homeboy_binary(handoff_refresh_options(
                    runner_id.to_string(),
                    mode,
                    requested,
                ))?;
                if exit_code != 0 || !report.daemon_refreshed {
                    return Err(handoff_identity_error(
                        runner_id,
                        requested,
                        configured.as_deref(),
                        daemon.as_deref(),
                    ));
                }
            }
            HandoffConvergenceAction::Refuse | HandoffConvergenceAction::Refresh(_) => {
                return Err(handoff_identity_error(
                    runner_id,
                    requested,
                    configured.as_deref(),
                    daemon.as_deref(),
                ));
            }
        }
    }
}

fn default_lab_staging_tunnel_mode() -> crate::RunnerTunnelMode {
    crate::RunnerTunnelMode::DirectSsh
}

/// Owned replay inputs plus the separately loaded durable plan.
#[derive(Debug, Clone, PartialEq)]
pub struct LabStagingRequest {
    pub recipe: LabStagingRecipe,
    pub durable_agent_task_plan: homeboy_agents::agent_task_scheduler::AgentTaskPlan,
}

/// Future staging adapters consume this owned request directly. The current
/// offload runtime remains untouched until it has an owned request boundary.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LabStagingExecutionRequest {
    pub recipe: LabStagingRecipe,
    pub durable_agent_task_plan: homeboy_agents::agent_task_scheduler::AgentTaskPlan,
}

impl From<LabStagingRequest> for LabStagingExecutionRequest {
    fn from(value: LabStagingRequest) -> Self {
        Self {
            recipe: value.recipe,
            durable_agent_task_plan: value.durable_agent_task_plan,
        }
    }
}

pub fn persist_lab_staging_recipe(
    run_id: &str,
    runner_id: &str,
    request: &LabOffloadRequest<'_>,
) -> Result<LabStagingRecipe> {
    persist_lab_staging_recipe_for_transport(
        run_id,
        runner_id,
        crate::RunnerTunnelMode::DirectSsh,
        request,
        false,
    )
}

fn persist_lab_staging_recipe_for_transport(
    run_id: &str,
    runner_id: &str,
    tunnel_mode: crate::RunnerTunnelMode,
    request: &LabOffloadRequest<'_>,
    local_output_run_id_emitted: bool,
) -> Result<LabStagingRecipe> {
    let recipe = LabStagingRecipe::from_request_with_transport(
        run_id,
        runner_id,
        tunnel_mode,
        request,
        local_output_run_id_emitted,
    )?;
    homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
        run_id,
        LAB_STAGING_RECIPE_ATTACHMENT_KIND,
        &recipe,
    )
    .map(|attachment| attachment.payload)
}

/// A private staging recipe is a typed protocol payload, so the daemon must
/// run this build before it reads one. A daemon of another build with work in
/// flight is left serving; the refusal routes this Cook to deferred staging.
fn ensure_current_controller_daemon() -> Result<homeboy_core::daemon::DaemonStartResult> {
    homeboy_core::daemon::ensure_running_current_build(homeboy_core::daemon::DEFAULT_ADDR)
        .map_err(lab_daemon_admission_error)
}

fn lab_daemon_admission_error(mut error: Error) -> Error {
    // Daemon admission happens before the controller job or any provider
    // dispatch. Preserve the source invocation as the only safe replay after
    // its one managed startup recovery.
    error.details["lab_daemon_admission"] = json!({
        "phase": "pre_provider",
        "provider_budget_consumed": false,
        "preserved_invocation": preserved_invocation(),
    });
    error
}

/// Controller-owned admission for a detached agent-task attempt.
/// No workspace side effect occurs before this returns an accepted controller job.
pub(crate) fn submit_detached_staging(
    run_id: &str,
    runner_id: &str,
    tunnel_mode: crate::RunnerTunnelMode,
    request: &LabOffloadRequest<'_>,
) -> Result<DetachedStagingSubmission> {
    submit_detached_staging_with_daemon_ensure(
        run_id,
        runner_id,
        tunnel_mode,
        request,
        ensure_current_controller_daemon,
        crate::resolve_runner_staging_transport,
    )
}

fn submit_detached_staging_with_daemon_ensure<Ensure>(
    run_id: &str,
    runner_id: &str,
    tunnel_mode: crate::RunnerTunnelMode,
    request: &LabOffloadRequest<'_>,
    ensure_daemon: Ensure,
    resolve_transport: impl FnOnce(
        &str,
    ) -> Result<
        crate::runner_staging_store::ProductionRunnerStagingTransport,
    >,
) -> Result<DetachedStagingSubmission>
where
    Ensure: FnOnce() -> Result<homeboy_core::daemon::DaemonStartResult>,
{
    // One store: the controller plan read and the staging job recorded against
    // it are one submission (#7505).
    let lab_lifecycle_store =
        homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    if !routing_ready() {
        return Err(Error::validation_invalid_argument(
            "lab_staging_adapter",
            "detached Lab offload requires a ready durable staging adapter",
            None,
            None,
        ));
    }
    if let Some(durable_plan) = request.durable_agent_task_plan {
        homeboy_agents::agent_task_lifecycle::record_lab_offload_phase_in_store(
            &lab_lifecycle_store,
            homeboy_agents::agent_task_lifecycle::LabOffloadPhaseRecord {
                requested_run_id: run_id,
                runner_id,
                phase: "materializing",
                remote_workspace: None,
                source_checkout: None,
                durable_plan: Some(durable_plan),
            },
        )?;
    }
    let daemon = match ensure_daemon() {
        Ok(daemon) => daemon,
        Err(daemon_error) => {
            return submit_deferred_runner_staging(
                run_id,
                runner_id,
                tunnel_mode,
                request,
                daemon_error,
                resolve_transport,
            )
            .map(|receipt| DetachedStagingSubmission::Deferred(Box::new(receipt)));
        }
    };
    let recipe = persist_lab_staging_recipe_for_transport(
        run_id,
        runner_id,
        tunnel_mode,
        request,
        request.local_output_file.is_some(),
    )?;
    let attachment = load_recipe_attachment(&lab_lifecycle_store, run_id)?;
    let plan = homeboy_agents::agent_task_lifecycle::load_controller_plan_in_store(
        &lab_lifecycle_store,
        run_id,
    )?;
    let envelope = LabStagingDispatchEnvelope::new(
        run_id,
        runner_id,
        LabStagingInputRef::AgentTaskAttempt {
            run_id: run_id.to_string(),
            recipe: LabStagingRecipeRef::from_authority(attachment.payload_digest, &plan)?,
        },
    );
    envelope.validate()?;
    if recipe.run_id != run_id || recipe.runner_id != runner_id {
        return Err(Error::internal_unexpected(
            "persisted Lab staging recipe changed its attempt identity",
        ));
    }

    let endpoint = format!("http://{}", daemon.address);
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| {
            Error::internal_unexpected(format!("build controller daemon client: {error}"))
        })?;
    // The run ID alone is not a sufficient idempotency scope: a retry can
    // reuse the reserved run identity while regenerating an immutable staging
    // envelope (for example when recovering from a pre-execution failure).
    // Bind submission identity to both the attempt and its canonical request,
    // so exact replays deduplicate and changed requests cannot collide.
    let staging_idempotency_key = lab_staging_idempotency_key(run_id, &envelope)?;
    let create = post_controller_job_with_retries(
        &client,
        format!("{endpoint}/controller/jobs"),
        Some(json!({
            "type": LAB_STAGING_DISPATCH_JOB_TYPE,
            "version": LAB_STAGING_DISPATCH_VERSION,
            "request": envelope,
            "idempotency_key": staging_idempotency_key,
        })),
        "create durable Lab staging controller job",
    )?;
    let job = create;
    validate_controller_job(&job)?;
    let job_id = job.id.to_string();
    homeboy_agents::agent_task_lifecycle::record_lab_staging_controller_job_in_store(
        &lab_lifecycle_store,
        run_id,
        runner_id,
        &job_id,
    )?;

    let started = post_controller_job_with_retries(
        &client,
        format!("{endpoint}/controller/jobs/{job_id}/start"),
        None,
        &format!("start durable Lab staging controller job `{job_id}`"),
    )?;
    validate_controller_job(&started)?;
    if started.id != job.id {
        return Err(Error::internal_unexpected(format!(
            "controller start returned job `{}` instead of requested job `{}`",
            started.id, job.id
        )));
    }
    Ok(DetachedStagingSubmission::Controller { job_id })
}

fn lab_staging_idempotency_key(
    run_id: &str,
    envelope: &LabStagingDispatchEnvelope,
) -> Result<String> {
    let request = serde_json::to_value(envelope).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize Lab staging idempotency request".to_string()),
        )
    })?;
    let canonical = canonical_json_bytes(&request).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("canonicalize Lab staging idempotency request".to_string()),
        )
    })?;
    Ok(format!(
        "lab-staging:{}",
        content_hash::sha256_hex(&[run_id.as_bytes(), b"\0", &canonical].concat())
    ))
}

/// The initiating client must distinguish a controller job from runner-owned
/// staging. They have separate status and reconciliation authorities.
pub(crate) enum DetachedStagingSubmission {
    Controller { job_id: String },
    Deferred(Box<crate::controller_fallback_projection::DeferredControllerReceipt>),
}

fn bind_cook_runner_mailbox(
    recipe: &LabStagingRecipe,
    session: &crate::RunnerSession,
    broker_token: Option<&str>,
) -> Result<Option<String>> {
    if homeboy_agents::agent_task_service::load_recipe_for_attempt(&recipe.run_id, None)?.is_none()
    {
        return Ok(None);
    }
    homeboy_agents::agent_task_service::bind_runner_input(
        &recipe.run_id,
        &recipe.runner_id,
        |relay| {
            crate::execution::daemon_api_post_json_for_session_with_broker_token(
                session,
                homeboy_core::provider_input::STEER_PATH,
                &json!(relay),
                broker_token,
            )
        },
    )
    .map(Some)
}

/// Explicit detached fallback after local controller admission has failed. The
/// resolver performs connectivity/capability observation before the runner's
/// durable staging mutation; no provider execution is available at this layer.
fn submit_deferred_runner_staging(
    run_id: &str,
    runner_id: &str,
    tunnel_mode: crate::RunnerTunnelMode,
    request: &LabOffloadRequest<'_>,
    daemon_error: Error,
    resolve_transport: impl FnOnce(
        &str,
    ) -> Result<
        crate::runner_staging_store::ProductionRunnerStagingTransport,
    >,
) -> Result<crate::controller_fallback_projection::DeferredControllerReceipt> {
    let plan = request.durable_agent_task_plan.ok_or_else(|| {
        Error::validation_invalid_argument(
            "durable_agent_task_plan",
            "controller fallback requires an explicit detached durable plan",
            Some(run_id.to_string()),
            None,
        )
    })?;
    let mut recipe = LabStagingRecipe::from_request_with_transport(
        run_id,
        runner_id,
        tunnel_mode,
        request,
        request.local_output_file.is_some(),
    )?;
    let lifecycle_store =
        homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let source_path = recipe.source_path.take().ok_or_else(|| {
        Error::validation_invalid_argument(
            "source_path",
            "controller fallback requires a source path to seal before detached staging",
            Some(run_id.to_string()),
            None,
        )
    })?;
    let (source_artifact, workspace) =
        materialize_deferred_source(&lifecycle_store, run_id, runner_id, plan, |control| {
            let materialized = if deferred_plan_requires_cook_workspace_stage(plan) {
                // A sealed source artifact strips Git metadata and extracts on
                // the runner as a plain file copy, so a Cook attempt routed
                // through it could never honor its plan's admission identity
                // attestation nor harvest a candidate patch (#15831). Stage the
                // Git workspace instead; the runner verifies the exact source and rebinds
                // the identity to it before execution.
                (
                    None,
                    Some(stage_deferred_cook_workspace(
                        request,
                        &mut recipe,
                        plan,
                        runner_id,
                        &source_path,
                        run_id,
                        control,
                    )?),
                )
            } else {
                let replay_snapshot = if recipe.expected_source_snapshot_identity.is_some() {
                    crate::lab::offload::workspace_stage::prepare_replay_snapshot(
                        &crate::load(runner_id)?,
                        &source_path,
                        recipe.expected_source_snapshot_identity.as_deref(),
                    )?
                } else {
                    None
                };
                let transfer_source = replay_snapshot.as_ref().map(|snapshot| snapshot.path());
                match SourceArtifactTransfer::from_directory_controlled(
                    format!("source-{run_id}"),
                    transfer_source.as_deref().unwrap_or(&source_path),
                    control,
                ) {
                    Ok(artifact) => (Some(artifact), None),
                    Err(artifact_error) => {
                        if !source_artifact_exceeds_transfer_bounds(&artifact_error) {
                            return Err(artifact_error);
                        }
                        // Large clean Git worktrees use Git staging. Non-Git sources retain the
                        // bounded sealed-artifact contract and surface their original
                        // containment/filtering failure.
                        let git_status = control.output_exact(
                            &mut homeboy_core::git::git_command(
                                &source_path,
                                &["status", "--porcelain=v1"],
                                &[],
                            ),
                            "inspect deferred source worktree",
                        )?;
                        if !git_status.status.success() {
                            return Err(artifact_error);
                        }
                        if !git_status.stdout.is_empty() {
                            return Err(artifact_error);
                        }
                        (
                            None,
                            Some(stage_deferred_cook_workspace(
                                request,
                                &mut recipe,
                                plan,
                                runner_id,
                                &source_path,
                                run_id,
                                control,
                            )?),
                        )
                    }
                }
            };
            Ok(materialized)
        })?;
    let _dispatch = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
        .into_guard("stage.lab.deferred_dispatch");
    let fallback_diagnostic = json!({
        "daemon_error": daemon_error.message,
        "phase": "pre_provider",
        "provider_budget_consumed": false,
    });
    let mut transport = resolve_transport(runner_id).map_err(|mut error| {
        error.details["controller_daemon_fallback"] = fallback_diagnostic.clone();
        error
    })?;
    let (session, broker_token) = transport.daemon_route();
    if let Some(mailbox) = bind_cook_runner_mailbox(&recipe, session, broker_token)? {
        recipe
            .job_override_env
            .insert(homeboy_core::provider_input::MAILBOX_ENV.into(), mailbox);
    }
    // Seal only after the workspace is resolved: a materialized workspace
    // rewrites the recipe argv to its runner-local paths above.
    // The portable recipe is the sealed staging authority. It deliberately
    // excludes the controller-local source path before crossing the runner API.
    let sealed_payload = canonical_json_bytes(&serde_json::to_value(&recipe).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize deferred staging recipe".to_string()),
        )
    })?)
    .map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("canonicalize deferred staging recipe".to_string()),
        )
    })?;
    let digest = format!("sha256:{}", content_hash::sha256_hex(&sealed_payload));
    let handoff = DirectLabHandoffEnvelope::new(
        homeboy_product_identity::build_identity().display,
        recipe,
        plan.clone(),
    );
    let envelope = RemoteRunnerStagingEnvelope::from_direct_handoff(
        &handoff,
        RunnerMaterializationAuthority {
            authority_id: format!("staging-{run_id}"),
            workspace_key: run_id.to_string(),
            source: SealedSourceAuthority::new(
                digest,
                String::from_utf8(sealed_payload).map_err(|error| {
                    Error::internal_unexpected(format!(
                        "deferred staging payload is not UTF-8: {error}"
                    ))
                })?,
            ),
            source_artifact,
            workspace,
        },
    )?;
    let deferred_receipt =
        crate::controller_fallback_projection::ControllerFallbackProjectionStore::open_default()?
            .submit_detached(&mut transport, &envelope)?;
    let mut attachment =
        serde_json::to_value(&deferred_receipt.runner_receipt).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize deferred staging receipt".into()),
            )
        })?;
    attachment["controller_daemon_fallback"] = fallback_diagnostic;
    homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
        run_id,
        DEFERRED_RUNNER_STAGING_RECEIPT_ATTACHMENT_KIND,
        &attachment,
    )?;
    homeboy_agents::agent_task_lifecycle::record_detached_lab_run(
        homeboy_agents::agent_task_lifecycle::DetachedLabRunRecord {
            run_id,
            runner_id,
            runner_job_id: &deferred_receipt.runner_receipt.handoff.runner_job_id,
            remote_workspace: "runner-staging",
            remote_command: &[],
        },
    )?;
    Ok(deferred_receipt)
}

fn materialize_deferred_source<T>(
    store: &homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    runner_id: &str,
    plan: &homeboy_agents::agent_task_scheduler::AgentTaskPlan,
    materialize: impl FnOnce(&crate::workspace::WorkspaceControl) -> Result<T>,
) -> Result<T> {
    // Detached controller workers do not inherit thread-local timing. Bind to
    // the lifecycle store's roots, not the worker's ambient installation.
    let _timing = homeboy_core::observation::phase_context::enter(Some((
        store.observation_db_path(),
        run_id.to_string(),
    )));
    let control = deferred_source_control(store, run_id, runner_id, plan);
    let result: Result<T> =
        homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time::<_, homeboy_core::Error>("stage.lab.source_materialization", || {
                control.checkpoint()?;
                let value = materialize(&control)?;
                control.checkpoint()?;
                ensure_deferred_source_active(store, run_id)?;
                Ok(value)
            });
    result.map_err(|mut error| {
        error.details["lab_source_materialization"] = json!({
            "phase": "source_materialization", "runner_job_accepted": false,
        });
        let _ = homeboy_agents::agent_task_lifecycle::record_pre_execution_failure_in_store(
            store,
            run_id,
            plan,
            "source_materialization",
            &error,
        );
        error
    })
}

fn ensure_deferred_source_active(
    store: &homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<()> {
    if store.read_record(run_id)?.state().is_terminal() {
        let mut error =
            Error::internal_unexpected("source materialization stopped before runner handoff");
        error.details["workspace_sync"] = json!({"cancelled": true});
        return Err(error.with_retryable(false));
    }
    Ok(())
}

fn deferred_source_control(
    store: &homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    runner_id: &str,
    plan: &homeboy_agents::agent_task_scheduler::AgentTaskPlan,
) -> crate::workspace::WorkspaceControl {
    let cancellation_store = store.clone();
    let cancellation_run = run_id.to_string();
    let control = workspace_stage_control(
        Some(plan),
        Arc::new(move || {
            ensure_deferred_source_active(&cancellation_store, &cancellation_run).is_err()
        }),
    );
    let progress_store = store.clone();
    let progress_run = run_id.to_string();
    let progress_runner = runner_id.to_string();
    let last_heartbeat = Mutex::new(None::<Instant>);
    control.with_checkpoint_observer(Arc::new(move || {
        let mut last = last_heartbeat
            .lock()
            .map_err(|_| Error::internal_unexpected("source progress lock poisoned"))?;
        if last.is_some_and(|last| last.elapsed() < Duration::from_secs(5)) {
            return Ok(());
        }
        homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .time::<_, homeboy_core::Error>(
                "stage.lab.source_materialization.checkpoint_record_writes",
                || {
                    homeboy_agents::agent_task_lifecycle::record_lab_offload_phase_in_store(
                        &progress_store,
                        homeboy_agents::agent_task_lifecycle::LabOffloadPhaseRecord {
                            requested_run_id: &progress_run,
                            runner_id: &progress_runner,
                            phase: "source_materialization",
                            remote_workspace: None,
                            source_checkout: None,
                            durable_plan: None,
                        },
                    )
                },
            )?;
        *last = Some(Instant::now());
        Ok(())
    }))
}

/// A controller-materialized workspace runs the recipe argv on the runner, so
/// the argv must be the stage's runner-local command. The controller argv still
/// names controller paths (e.g. an inlined agent-task plan's workspace root)
/// that do not exist on the runner (#15226).
fn bind_recipe_to_materialized_workspace(recipe: &mut LabStagingRecipe, remote_command: &[String]) {
    recipe.normalized_args = remote_command.to_vec();
}

/// Whether the deferred fallback's durable plan binds a Cook workspace
/// admission identity, which only a controller-routed workspace stage can
/// carry to the runner.
fn deferred_plan_requires_cook_workspace_stage(
    plan: &homeboy_agents::agent_task_scheduler::AgentTaskPlan,
) -> bool {
    plan.tasks.iter().any(|task| {
        task.metadata
            .get("cook_workspace_identity")
            .is_some_and(|identity| !identity.is_null())
    })
}

/// Stage the deferred fallback's source through the controller-routed workspace
/// bundle authority and bind the sealed recipe argv to its runner-local paths.
#[allow(clippy::too_many_arguments)]
fn stage_deferred_cook_workspace(
    request: &LabOffloadRequest<'_>,
    recipe: &mut LabStagingRecipe,
    plan: &homeboy_agents::agent_task_scheduler::AgentTaskPlan,
    runner_id: &str,
    source_path: &std::path::Path,
    run_id: &str,
    control: &crate::workspace::WorkspaceControl,
) -> Result<ControllerWorkspaceMaterialization> {
    let stage =
        crate::lab::offload::workspace_stage::prepare_lab_offload_workspace_stage_controlled(
            request,
            recipe.command.clone(),
            crate::lab_plan::base_lab_plan(None),
            runner_id,
            source_path,
            recipe.review_subdirectory.as_deref(),
            &["homeboy".to_string()],
            request.job_overrides.workspace_root.as_deref(),
            Some(run_id.to_string()),
            &recipe.normalized_args,
            Some(run_id),
            control,
        )?;
    bind_recipe_to_materialized_workspace(recipe, &stage.remote_command);
    Ok(ControllerWorkspaceMaterialization::new(
        stage.remote_cwd.clone(),
        stage.remote_cwd,
        stage.synced.snapshot_identity,
        stage.synced.prepared_workspace_lease.ok_or_else(|| {
            Error::internal_unexpected(
                "controller-materialized Git workspace did not report its runner lease",
            )
        })?,
        stage
            .synced
            .current_workspace
            .source_commit
            .ok_or_else(|| {
                Error::internal_unexpected(
                    "controller-materialized Git workspace did not report its source commit",
                )
            })?,
        run_id,
        canonical_digest(plan)?,
    ))
}

fn source_artifact_exceeds_transfer_bounds(error: &Error) -> bool {
    let Some(source_package) = error.details.get("source_package") else {
        return false;
    };
    if source_package.get("schema").and_then(Value::as_str)
        != Some("homeboy/source-package-limit-diagnostic/v1")
    {
        return false;
    }
    let measured_entries = source_package
        .pointer("/measured/file_count")
        .and_then(Value::as_u64);
    let measured_bytes = source_package
        .pointer("/measured/bytes")
        .and_then(Value::as_u64);
    let entry_limit = source_package
        .pointer("/limits/entry_limit")
        .and_then(Value::as_u64);
    let byte_limit = source_package
        .pointer("/limits/byte_limit")
        .and_then(Value::as_u64);
    let file_byte_limit = source_package
        .pointer("/limits/file_byte_limit")
        .and_then(Value::as_u64);
    matches!((measured_entries, entry_limit), (Some(measured), Some(limit)) if measured > limit)
        || matches!((measured_bytes, byte_limit), (Some(measured), Some(limit)) if measured > limit)
        || matches!((measured_bytes, file_byte_limit), (Some(measured), Some(limit)) if measured > limit)
}

/// A response can be lost after the daemon accepted the request. Create uses
/// the attempt and canonical request as its idempotency key; replaying start
/// targets that same job ID. Both operations can therefore be retried without
/// admitting another controller execution.
fn post_controller_job_with_retries(
    client: &Client,
    url: String,
    body: Option<Value>,
    operation: &str,
) -> Result<homeboy_core::api_jobs::Job> {
    let mut last_failure = None;
    for attempt in 1..=CONTROLLER_SUBMISSION_ATTEMPTS {
        let request = client.post(&url);
        let request = if let Some(body) = &body {
            request.json(body)
        } else {
            request
        };
        match request.send() {
            Ok(response) => {
                let status = response.status();
                match response.json::<Value>() {
                    Ok(value) => match controller_job_from_response(&value, status.as_u16()) {
                        Ok(job) => return Ok(job),
                        Err(error) => return Err(error),
                    },
                    Err(error) => {
                        last_failure = Some(format!("response parse failed after send: {error}"));
                    }
                }
            }
            Err(error) => last_failure = Some(format!("connection or timeout after send: {error}")),
        }
        if attempt < CONTROLLER_SUBMISSION_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(50 * attempt as u64));
        }
    }
    Err(Error::internal_unexpected(format!(
        "{operation} did not receive a valid response after {CONTROLLER_SUBMISSION_ATTEMPTS} idempotent attempts; the durable request may have been accepted, so retry this same run identity to reconcile it: {}",
        last_failure.unwrap_or_else(|| "unknown transport failure".to_string())
    ))
    .with_retryable(true))
}

fn controller_job_from_response(value: &Value, status: u16) -> Result<homeboy_core::api_jobs::Job> {
    if status >= 400 || value.get("success").and_then(Value::as_bool) != Some(true) {
        let error = Error::internal_unexpected(format!(
            "controller daemon rejected Lab staging job: {value}"
        ));
        // A stale daemon lease is a control-plane condition (e.g. the daemon
        // still serving a replaced binary), not bad Cook input. Mark it
        // retryable so the Cook is not terminated as `invalid_input`
        // (homeboy#15806).
        return Err(if controller_rejection_is_stale_lease(value) {
            error.with_retryable(true)
        } else {
            error
        });
    }
    serde_json::from_value(
        value
            .pointer("/data/body/job")
            .cloned()
            .ok_or_else(|| Error::internal_unexpected("controller daemon response has no job"))?,
    )
    .map_err(|error| {
        Error::internal_json(error.to_string(), Some("parse controller job".to_string()))
    })
}

fn controller_rejection_is_stale_lease(value: &Value) -> bool {
    ["/error/message", "/data/message", "/message"]
        .iter()
        .filter_map(|pointer| value.pointer(pointer).and_then(Value::as_str))
        .any(|message| message.contains("daemon lease is not fresh"))
}

fn validate_controller_job(job: &homeboy_core::api_jobs::Job) -> Result<()> {
    if job.operation != format!("controller.{LAB_STAGING_DISPATCH_JOB_TYPE}")
        || !matches!(
            job.status,
            homeboy_core::api_jobs::JobStatus::Queued | homeboy_core::api_jobs::JobStatus::Running
        )
    {
        return Err(Error::internal_unexpected(
            "controller daemon returned an invalid Lab staging job identity or state",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LabStagingRecipeRef {
    pub attachment_digest: String,
    pub durable_plan_id: String,
    pub canonical_plan_digest: String,
}

fn canonical_digest<T: Serialize>(value: &T) -> Result<String> {
    let bytes = canonical_json_bytes(value).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize canonical durable Lab workspace state".to_string()),
        )
    })?;
    Ok(format!("sha256:{}", content_hash::sha256_hex(&bytes)))
}

/// Shared identity header carried by every durable Lab stage
/// (schema + run/runner identity + recipe/plan digests). The per-stage
/// `validate` methods all bind their state to the same request identity; this
/// centralizes that check so each `validate` only asserts its own extra fields.
///
/// Returns `Ok(true)` when the header matches the request, `Ok(false)` on any
/// mismatch (schema, run id, runner id, recipe digest, or plan digest), and
/// propagates a digest-computation error.
fn durable_stage_header_matches(
    schema: &str,
    expected_schema: &str,
    run_id: &str,
    runner_id: &str,
    recipe_digest: &str,
    plan_digest: &str,
    request: &LabStagingExecutionRequest,
) -> Result<bool> {
    Ok(schema == expected_schema
        && run_id == request.recipe.run_id
        && runner_id == request.recipe.runner_id
        && recipe_digest == canonical_digest(&request.recipe)?
        && plan_digest == canonical_digest(&request.durable_agent_task_plan)?)
}

/// The uniform "missing, tampered, or bound to different run inputs" validation
/// error every durable Lab stage raises when its persisted state fails to bind
/// to the current run. `field` is the argument name; `subject` is the stage's
/// operator-facing noun (e.g. "dispatch receipt", "durable runtime state").
fn durable_stage_tamper_error(field: &'static str, subject: &str) -> Error {
    Error::validation_invalid_argument(
        field,
        format!("Lab staging {subject} is missing, tampered, or bound to different run inputs"),
        None,
        None,
    )
}

/// Complete, owner-only output of the one admitted production boundary. Later
/// stages consume this attachment rather than recomputing or re-syncing it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct DurableLabWorkspaceStage {
    schema: String,
    run_id: String,
    runner_id: String,
    recipe_digest: String,
    plan_digest: String,
    source_snapshot_id: String,
    workspace_id: String,
    remote_cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    homeboy_handoff_identity: Option<LabHandoffHomeboyIdentity>,
    stage: Value,
}

/// Owner-only receipt for all runtime side effects. The workspace attachment
/// supplies inputs; this attachment is the immutable recovery authority once
/// rig, extension, and runtime publication have completed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct DurableLabRuntimeStage {
    schema: String,
    run_id: String,
    runner_id: String,
    recipe_digest: String,
    plan_digest: String,
    workspace_id: String,
    runtime_id: String,
    output: Value,
}

/// Immutable receipt for the dependency boundary. `dispatch_inputs` is the
/// complete post-hydration handoff: later stages consume it rather than loading
/// mutable runner state or replaying hydration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct DurableLabHydrationStage {
    schema: String,
    run_id: String,
    runner_id: String,
    recipe_digest: String,
    plan_digest: String,
    workspace_id: String,
    runtime_id: String,
    hydration_id: String,
    plan: Value,
    hydration_record: Value,
    hydration_metadata: Value,
    execution_ids: Vec<String>,
    dispatch_inputs: Value,
}

/// Immutable private proof of the accepted child. Secrets and admission tokens
/// stay process-local; recovery retains only stable identities and digests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DurableLabDispatchReceipt {
    schema: String,
    run_id: String,
    runner_id: String,
    recipe_digest: String,
    workspace_attachment_digest: String,
    runtime_attachment_digest: String,
    hydration_attachment_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon_lease_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reservation_job_id: Option<String>,
    runner_job_id: String,
    remote_workspace: String,
    remote_command: Vec<String>,
    workload_identity: String,
    /// Optional for receipts persisted before handoff execution evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    homeboy_handoff_execution_evidence: Option<LabHandoffExecutionEvidence>,
}

/// Written only after the runner's terminal state has been read and projected
/// into the controller lifecycle. It is intentionally identity/status-only.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DurableLabTerminalReceipt {
    schema: String,
    run_id: String,
    runner_id: String,
    runner_job_id: String,
    status: String,
}

impl DurableLabTerminalReceipt {
    fn validate(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<()> {
        if self.schema != "homeboy/durable-lab-terminal-receipt/v1"
            || self.run_id != request.recipe.run_id
            || self.runner_id != request.recipe.runner_id
            || checkpoint.final_runner_job_id.as_deref() != Some(self.runner_job_id.as_str())
            || !matches!(self.status.as_str(), "succeeded" | "failed" | "cancelled")
        {
            return Err(Error::validation_invalid_argument("durable_terminal_receipt", "Lab staging terminal receipt is missing, tampered, or does not match the authoritative runner job", None, None));
        }
        Ok(())
    }
}

impl DurableLabDispatchReceipt {
    fn validate(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<()> {
        let live_admission = self
            .daemon_lease_id
            .as_deref()
            .is_some_and(|value| !value.is_empty())
            && self
                .reservation_job_id
                .as_deref()
                .is_some_and(|value| !value.is_empty());
        let recovered_admission =
            if self.daemon_lease_id.is_none() && self.reservation_job_id.is_none() {
                homeboy_agents::agent_task_lifecycle::accepted_lab_runner_job_identity(
                    &request.recipe.run_id,
                )?
                .is_some_and(|identity| {
                    identity.run_id == request.recipe.run_id
                        && identity.runner_id == request.recipe.runner_id
                        && identity.runner_job_id == self.runner_job_id
                })
            } else {
                false
            };
        let authority_valid = live_admission || recovered_admission;
        if self.schema != "homeboy/durable-lab-dispatch-receipt/v1"
            || self.run_id != request.recipe.run_id
            || self.runner_id != request.recipe.runner_id
            || self.recipe_digest != canonical_digest(&request.recipe)?
            || self.workspace_attachment_digest.is_empty()
            || self.runtime_attachment_digest.is_empty()
            || self.hydration_attachment_digest.is_empty()
            || !authority_valid
            || self.runner_job_id.is_empty()
            || self.remote_workspace.is_empty()
            || self.remote_command.is_empty()
            || self.workload_identity.is_empty()
            || checkpoint
                .final_runner_job_id
                .as_deref()
                .is_some_and(|id| id != self.runner_job_id)
        {
            return Err(durable_stage_tamper_error(
                "durable_dispatch_receipt",
                "dispatch receipt",
            ));
        }
        Ok(())
    }
}

impl DurableLabRuntimeStage {
    fn validate(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<()> {
        if !durable_stage_header_matches(
            &self.schema,
            "homeboy/durable-lab-runtime-stage/v1",
            &self.run_id,
            &self.runner_id,
            &self.recipe_digest,
            &self.plan_digest,
            request,
        )? || self.output.get("remote_cwd").and_then(Value::as_str)
            != Some(self.workspace_id.as_str())
            || self.runtime_id.trim().is_empty()
            || checkpoint.workspace_id.as_deref() != Some(self.workspace_id.as_str())
            || checkpoint
                .runtime_id
                .as_deref()
                .is_some_and(|id| id != self.runtime_id)
        {
            return Err(durable_stage_tamper_error(
                "durable_runtime_stage",
                "durable runtime state",
            ));
        }
        Ok(())
    }
}

impl DurableLabHydrationStage {
    fn validate(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        workspace: &DurableLabWorkspaceStage,
        runtime: &DurableLabRuntimeStage,
    ) -> Result<()> {
        let step_execution_ids = self
            .hydration_metadata
            .get("steps")
            .and_then(Value::as_array)
            .map(|steps| {
                steps
                    .iter()
                    .filter_map(|step| step.get("job_id").and_then(Value::as_str))
                    .filter(|id| !id.trim().is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !durable_stage_header_matches(
            &self.schema,
            "homeboy/durable-lab-hydration-stage/v1",
            &self.run_id,
            &self.runner_id,
            &self.recipe_digest,
            &self.plan_digest,
            request,
        )? || self.workspace_id != workspace.workspace_id
            || self.runtime_id != runtime.runtime_id
            || self.hydration_id != canonical_digest(&self.hydration_record)?
            || self
                .hydration_metadata
                .get("schema")
                .and_then(Value::as_str)
                != Some(crate::lab::offload::HYDRATION_SCHEMA)
            || !self
                .hydration_metadata
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| {
                    crate::lab::offload::RECORDED_HYDRATION_STATUSES.contains(&status)
                })
            || self.hydration_metadata != hydration_metadata_from_record(&self.hydration_record)
            || self.execution_ids != step_execution_ids
            || self.dispatch_inputs.get("workspace_stage") != Some(&workspace.stage)
            || self.dispatch_inputs.get("runtime_output") != Some(&runtime.output)
            || self.dispatch_inputs.get("plan") != Some(&self.plan)
            || checkpoint.hydration_id.as_deref() != Some(self.hydration_id.as_str())
        {
            return Err(durable_stage_tamper_error(
                "durable_hydration_stage",
                "durable hydration receipt",
            ));
        }
        Ok(())
    }
}

fn hydration_metadata_from_record(record: &Value) -> Value {
    match record {
        Value::Object(value) if value.len() == 1 => match value.iter().next() {
            Some((kind, Value::Object(payload))) if kind == "NotApplied" => json!({
                "schema": crate::lab::offload::HYDRATION_SCHEMA,
                "status": crate::lab::offload::NOT_APPLIED,
                "reason": payload.get("reason").cloned().unwrap_or(Value::Null),
            }),
            Some((kind, payload)) if kind == "Applied" => payload.clone(),
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

impl DurableLabWorkspaceStage {
    fn review_subdirectory(&self) -> Result<Option<&Path>> {
        match self.stage.get("review_subdirectory") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value))
                if validate_review_subdirectory(Path::new(value)).is_ok() =>
            {
                Ok(Some(Path::new(value)))
            }
            _ => Err(durable_stage_tamper_error(
                "durable_workspace_stage",
                "review subdirectory",
            )),
        }
    }

    fn command_cwd(&self) -> Result<String> {
        Ok(crate::lab::offload::workspace_command_cwd(
            &self.remote_cwd,
            self.review_subdirectory()?,
        ))
    }

    fn validate(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<()> {
        if !durable_stage_header_matches(
            &self.schema,
            "homeboy/durable-lab-workspace-stage/v1",
            &self.run_id,
            &self.runner_id,
            &self.recipe_digest,
            &self.plan_digest,
            request,
        )? || self.remote_cwd.trim().is_empty()
            || self.source_snapshot_id.trim().is_empty()
            || self.workspace_id != self.remote_cwd
            || (request.recipe.review_subdirectory.is_some()
                && self.review_subdirectory()? != request.recipe.review_subdirectory.as_deref())
            || self
                .stage
                .pointer("/source_snapshot/workspace_snapshot_identity")
                .and_then(Value::as_str)
                != Some(self.source_snapshot_id.as_str())
            || self
                .stage
                .pointer("/source_snapshot/remote_path")
                .and_then(Value::as_str)
                != Some(self.remote_cwd.as_str())
        {
            return Err(durable_stage_tamper_error(
                "durable_workspace_stage",
                "durable workspace state",
            ));
        }
        if let (Some(source), Some(workspace)) =
            (&checkpoint.source_snapshot_id, &checkpoint.workspace_id)
        {
            if source != &self.source_snapshot_id || workspace != &self.workspace_id {
                return Err(Error::validation_invalid_argument(
                    "checkpoint",
                    "Lab staging checkpoint does not match its durable workspace state",
                    None,
                    None,
                ));
            }
        }
        Ok(())
    }
}

impl LabStagingRecipeRef {
    pub(crate) fn from_authority(
        attachment_digest: String,
        plan: &homeboy_agents::agent_task_scheduler::AgentTaskPlan,
    ) -> Result<Self> {
        Ok(Self {
            attachment_digest,
            durable_plan_id: plan.plan_id.clone(),
            canonical_plan_digest: canonical_digest(plan)?,
        })
    }

    fn validate(&self) -> Result<()> {
        if !self.attachment_digest.starts_with("sha256:")
            || self.durable_plan_id.trim().is_empty()
            || !self.canonical_plan_digest.starts_with("sha256:")
        {
            return Err(Error::validation_invalid_argument(
                "recipe_ref",
                "Lab staging recipe reference requires attachment, plan id, and canonical plan digests",
                None,
                None,
            ));
        }
        Ok(())
    }
}

/// The dependency hydration steps a Lab staged run recorded in its immutable
/// hydration stage receipt (#19838). Empty when the run recorded none.
pub fn recorded_lab_hydration_steps(
    run_id: &str,
) -> Result<Vec<crate::lab::offload::LabWorkspaceHydrationStep>> {
    let Some(stage) = homeboy_agents::agent_task_lifecycle::try_load_private_run_attachment::<
        DurableLabHydrationStage,
    >(run_id, DURABLE_LAB_HYDRATION_STAGE_ATTACHMENT_KIND)?
    else {
        return Ok(Vec::new());
    };
    let steps = stage
        .payload
        .hydration_metadata
        .get("steps")
        .cloned()
        .unwrap_or_else(|| json!([]));
    serde_json::from_value(steps).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("read recorded Lab hydration steps".to_string()),
        )
    })
}

pub fn load_lab_staging_recipe(run_id: &str) -> Result<LabStagingRequest> {
    let store = homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    load_lab_staging_recipe_in_store(&store, run_id)
}

fn load_recipe_attachment(
    store: &homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<homeboy_agents::agent_task_lifecycle::PrivateRunAttachment<LabStagingRecipe>> {
    homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<LabStagingRecipe>(
        run_id,
        LAB_STAGING_RECIPE_ATTACHMENT_KIND,
    )
    .map_err(|error| {
        if error.details.get("json_parse").is_some() {
            if let Err(persist_error) =
                homeboy_agents::agent_task_lifecycle::record_lab_staging_json_error(
                    store,
                    run_id,
                    "loading_recipe",
                    LAB_STAGING_RECIPE_ATTACHMENT_KIND,
                    &error,
                )
            {
                return persist_error;
            }
        }
        error
    })
}

fn load_lab_staging_recipe_in_store(
    store: &homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<LabStagingRequest> {
    let attachment = load_recipe_attachment(store, run_id)?;
    let recipe = attachment.payload;
    recipe.validate()?;
    if recipe.run_id != run_id {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "Lab staging recipe run identity does not match its requested attempt",
            None,
            None,
        ));
    }
    let record = homeboy_agents::agent_task_lifecycle::status_in_store(store, run_id)?;
    if record.run_id != recipe.run_id {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "Lab staging recipe must bind to the closed agent-task attempt identity",
            None,
            None,
        ));
    }
    let durable_agent_task_plan =
        homeboy_agents::agent_task_lifecycle::load_controller_plan_in_store(store, run_id)?;
    if durable_agent_task_plan.plan_id != record.plan_id {
        return Err(Error::validation_invalid_argument(
            "plan_id",
            "Lab staging recipe durable plan does not match its agent-task attempt",
            None,
            None,
        ));
    }
    Ok(LabStagingRequest {
        recipe,
        durable_agent_task_plan,
    })
}

fn load_validated_staging_request(
    run_id: &str,
    runner_id: &str,
    recipe_ref: &LabStagingRecipeRef,
) -> Result<LabStagingExecutionRequest> {
    recipe_ref.validate()?;
    let store = homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let attachment = load_recipe_attachment(&store, run_id)?;
    let staging = load_lab_staging_recipe_in_store(&store, run_id)?;
    if attachment.payload_digest != recipe_ref.attachment_digest
        || staging.recipe.runner_id != runner_id
        || staging.durable_agent_task_plan.plan_id != recipe_ref.durable_plan_id
        || canonical_digest(&staging.durable_agent_task_plan)? != recipe_ref.canonical_plan_digest
    {
        return Err(Error::validation_invalid_argument(
            "recipe_ref",
            "Lab staging recovery binding does not match the authoritative recipe attachment, runner, or controller plan",
            None,
            None,
        ));
    }
    Ok(staging.into())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LabStagingInputRef {
    /// Resolution reads the controller-owned agent-task attempt record and plan.
    /// It deliberately cannot name a URI, file, or raw replay payload.
    AgentTaskAttempt {
        run_id: String,
        recipe: LabStagingRecipeRef,
    },
}

impl LabStagingInputRef {
    fn run_id(&self) -> &str {
        match self {
            Self::AgentTaskAttempt { run_id, .. } => run_id,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.run_id().trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "input.run_id",
                "Lab staging input requires a non-empty durable agent-task attempt id",
                None,
                None,
            ));
        }
        match self {
            Self::AgentTaskAttempt { recipe, .. } => recipe.validate()?,
        }
        Ok(())
    }
}

/// Immutable recipe for one agent-task attempt's Lab staging and dispatch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LabStagingDispatchEnvelope {
    pub schema: String,
    pub run_id: String,
    pub runner_id: String,
    pub input: LabStagingInputRef,
}

impl LabStagingDispatchEnvelope {
    pub fn new(
        run_id: impl Into<String>,
        runner_id: impl Into<String>,
        input: LabStagingInputRef,
    ) -> Self {
        Self {
            schema: LAB_STAGING_DISPATCH_SCHEMA.to_string(),
            run_id: run_id.into(),
            runner_id: runner_id.into(),
            input,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.schema != LAB_STAGING_DISPATCH_SCHEMA
            || self.run_id.trim().is_empty()
            || self.runner_id.trim().is_empty()
        {
            return Err(Error::validation_invalid_argument(
                "lab_staging_dispatch",
                "Lab staging dispatch requires its v1 schema, run_id, runner_id, and durable input reference",
                None,
                None,
            ));
        }
        self.input.validate()?;
        if self.input.run_id() != self.run_id {
            return Err(Error::validation_invalid_argument(
                "input.run_id",
                "Lab staging input attempt id must match the immutable envelope run_id",
                Some(self.input.run_id().to_string()),
                None,
            ));
        }
        Ok(())
    }

    fn public_projection(&self) -> Value {
        json!({
            "schema": LAB_STAGING_DISPATCH_SCHEMA,
            "run_id": self.run_id,
            "runner_id": self.runner_id,
            "state": "accepted",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum LabStagingPhase {
    AcceptedMaterializeWorkspace,
    MaterializeRuntime,
    HydrateDependencies,
    DispatchRunner,
    ObserveRunner,
    Completed,
}

/// An operation is durably declared before its remote effect. Its fixed name is
/// also the idempotency/reconciliation key used after a controller restart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct LabStagingStageIntent {
    pub stage: LabStagingPhase,
    pub operation_id: String,
}

/// Retain partial/uncertain workspace effects with the intent even when the
/// controller job is cancelled and its public error is replaced by cancellation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LabWorkspaceConstructionFailure {
    pub code: String,
    pub message: String,
    pub details: Value,
}

/// Private recovery state. Identities are references rather than output blobs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LabStagingCheckpoint {
    pub schema: String,
    pub run_id: String,
    pub runner_id: String,
    pub input: LabStagingInputRef,
    pub phase: LabStagingPhase,
    pub source_snapshot_id: Option<String>,
    pub workspace_id: Option<String>,
    pub runtime_id: Option<String>,
    pub hydration_id: Option<String>,
    pub final_runner_job_id: Option<String>,
    pub stage_intent: Option<LabStagingStageIntent>,
    #[serde(default)]
    pub phase_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_construction_failure: Option<LabWorkspaceConstructionFailure>,
}

impl LabStagingCheckpoint {
    fn initial(envelope: &LabStagingDispatchEnvelope) -> Self {
        Self {
            schema: LAB_STAGING_CHECKPOINT_SCHEMA.to_string(),
            run_id: envelope.run_id.clone(),
            runner_id: envelope.runner_id.clone(),
            input: envelope.input.clone(),
            phase: LabStagingPhase::AcceptedMaterializeWorkspace,
            source_snapshot_id: None,
            workspace_id: None,
            runtime_id: None,
            hydration_id: None,
            final_runner_job_id: None,
            stage_intent: None,
            phase_started_at: None,
            workspace_construction_failure: None,
        }
    }

    fn public_projection(&self) -> Value {
        json!({
            "run_id": self.run_id,
            "runner_id": self.runner_id,
            "phase": match self.phase {
                LabStagingPhase::AcceptedMaterializeWorkspace => "accepted_materialize_workspace",
                LabStagingPhase::MaterializeRuntime => "materialize_runtime",
                LabStagingPhase::HydrateDependencies => "hydrate_dependencies",
                LabStagingPhase::DispatchRunner => "dispatch_runner",
                LabStagingPhase::ObserveRunner => "observe_runner",
                LabStagingPhase::Completed => "completed",
            },
            "final_runner_job_id": self.final_runner_job_id,
            "workspace_construction_failure": self.workspace_construction_failure.as_ref().map(|failure| json!({
                "code": failure.code,
                "custody_retained": true,
            })),

        })
    }

    fn phase_timing_name(phase: &LabStagingPhase) -> &'static str {
        match phase {
            LabStagingPhase::AcceptedMaterializeWorkspace => "workspace",
            LabStagingPhase::MaterializeRuntime => "runtime",
            LabStagingPhase::HydrateDependencies => "hydration",
            LabStagingPhase::DispatchRunner => "dispatch",
            LabStagingPhase::ObserveRunner => "observe",
            LabStagingPhase::Completed => "completed",
        }
    }

    fn start_phase_timing(&mut self) {
        self.phase_started_at
            .get_or_insert_with(|| chrono::Utc::now().to_rfc3339());
    }

    fn finish_phase_timing(&mut self, status: &str) {
        let Some(started_at) = self.phase_started_at.take() else {
            return;
        };
        let result =
            homeboy_core::observation::ObservationStore::open_initialized().and_then(|store| {
                store.finish_run_phase(
                    &self.run_id,
                    &format!("stage.lab.{}", Self::phase_timing_name(&self.phase)),
                    &started_at,
                    status != "succeeded",
                )
            });
        if let Err(error) = result {
            homeboy_core::log_status!("observe", "phase timing persistence failed: {}", error);
        }
    }

    fn validate(&self) -> Result<()> {
        if self.schema != LAB_STAGING_CHECKPOINT_SCHEMA
            || self.run_id.trim().is_empty()
            || self.runner_id.trim().is_empty()
        {
            return Err(Error::validation_invalid_argument(
                "checkpoint",
                "Lab staging checkpoint requires its v1 schema and immutable run/runner ids",
                None,
                None,
            ));
        }
        if self
            .phase_started_at
            .as_deref()
            .is_some_and(|start| chrono::DateTime::parse_from_rfc3339(start).is_err())
        {
            return Err(Error::validation_invalid_argument(
                "checkpoint.phase_started_at",
                "phase start must be an RFC3339 timestamp",
                None,
                None,
            ));
        }
        self.input.validate()?;
        if self.input.run_id() != self.run_id {
            return Err(Error::validation_invalid_argument(
                "checkpoint.input.run_id",
                "Lab staging checkpoint input attempt id must match run_id",
                Some(self.input.run_id().to_string()),
                None,
            ));
        }
        let non_empty = |name: &str, value: &Option<String>| -> Result<()> {
            if value
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
            {
                return Err(Error::validation_invalid_argument(
                    format!("checkpoint.{name}"),
                    "Lab staging identity values must be non-empty when present",
                    None,
                    None,
                ));
            }
            Ok(())
        };
        for (name, value) in [
            ("source_snapshot_id", &self.source_snapshot_id),
            ("workspace_id", &self.workspace_id),
            ("runtime_id", &self.runtime_id),
            ("hydration_id", &self.hydration_id),
            ("final_runner_job_id", &self.final_runner_job_id),
        ] {
            non_empty(name, value)?;
        }
        if let Some(intent) = &self.stage_intent {
            let expected = self.operation_id_for_phase();
            if self.phase == LabStagingPhase::Completed
                || intent.stage != self.phase
                || intent.operation_id != expected
            {
                return Err(Error::validation_invalid_argument(
                    "checkpoint.stage_intent",
                    format!("Lab staging intent must bind the current incomplete stage to its immutable operation id (intent={:?}:{}, phase={:?}, expected={expected})", intent.stage, intent.operation_id, self.phase),
                    None,
                    None,
                ));
            }
        }
        let has = |value: &Option<String>| value.is_some();
        let required = match self.phase {
            LabStagingPhase::AcceptedMaterializeWorkspace => 0,
            LabStagingPhase::MaterializeRuntime => 2,
            LabStagingPhase::HydrateDependencies => 3,
            LabStagingPhase::DispatchRunner => 4,
            LabStagingPhase::ObserveRunner | LabStagingPhase::Completed => 5,
        };
        let identities = [
            &self.source_snapshot_id,
            &self.workspace_id,
            &self.runtime_id,
            &self.hydration_id,
            &self.final_runner_job_id,
        ];
        if identities[..required].iter().any(|value| !has(value))
            || identities[required..].iter().any(|value| has(value))
        {
            return Err(Error::validation_invalid_argument(
                "checkpoint.phase",
                "Lab staging checkpoint fields must exactly represent completed side effects before its next action",
                None,
                None,
            ));
        }
        Ok(())
    }

    fn validate_identity_matches(&self, prior: &Self) -> Result<()> {
        if self.run_id != prior.run_id
            || self.runner_id != prior.runner_id
            || self.input != prior.input
        {
            return Err(Error::validation_invalid_argument(
                "checkpoint",
                "Lab staging execution cannot change immutable run, runner, or input identity",
                Some(self.run_id.clone()),
                None,
            ));
        }
        Ok(())
    }

    fn validated_transition(prior: &Self, next: Self) -> Result<Self> {
        next.validate()?;
        next.validate_identity_matches(prior)?;
        let rank = |phase: &LabStagingPhase| match phase {
            LabStagingPhase::AcceptedMaterializeWorkspace => 0,
            LabStagingPhase::MaterializeRuntime => 1,
            LabStagingPhase::HydrateDependencies => 2,
            LabStagingPhase::DispatchRunner => 3,
            LabStagingPhase::ObserveRunner => 4,
            LabStagingPhase::Completed => 5,
        };
        if rank(&next.phase) < rank(&prior.phase) {
            return Err(Error::validation_invalid_argument(
                "checkpoint.phase",
                "Lab staging checkpoint transition cannot regress",
                None,
                None,
            ));
        }
        for (name, before, after) in [
            (
                "source_snapshot_id",
                &prior.source_snapshot_id,
                &next.source_snapshot_id,
            ),
            ("workspace_id", &prior.workspace_id, &next.workspace_id),
            ("runtime_id", &prior.runtime_id, &next.runtime_id),
            ("hydration_id", &prior.hydration_id, &next.hydration_id),
            (
                "final_runner_job_id",
                &prior.final_runner_job_id,
                &next.final_runner_job_id,
            ),
        ] {
            if before.is_some() && before != after {
                return Err(Error::validation_invalid_argument(format!("checkpoint.{name}"), "Lab staging checkpoint transition cannot remove or change an authoritative identity", None, None));
            }
        }
        Ok(next)
    }

    /// The sole side effect that may run when resuming this checkpoint.
    fn next_action(&self) -> LabStagingPhase {
        self.phase.clone()
    }

    fn operation_id_for_phase(&self) -> String {
        let stage = match self.phase {
            LabStagingPhase::AcceptedMaterializeWorkspace => "workspace",
            LabStagingPhase::MaterializeRuntime => "runtime",
            LabStagingPhase::HydrateDependencies => "hydration",
            LabStagingPhase::DispatchRunner => "dispatch",
            LabStagingPhase::ObserveRunner => "observe",
            LabStagingPhase::Completed => "completed",
        };
        format!("{}:{stage}", self.run_id)
    }

    fn intent_for_current_action(&self) -> LabStagingStageIntent {
        LabStagingStageIntent {
            stage: self.phase.clone(),
            operation_id: self.operation_id_for_phase(),
        }
    }
}

/// Project only checkpointed staging work into the public parent run. The
/// controller job can resume after a crash, so reporting an uncheckpointed
/// transition would make status claim work that recovery may repeat.
fn lifecycle_phase_for_checkpoint(phase: &LabStagingPhase) -> Option<&'static str> {
    match phase {
        LabStagingPhase::AcceptedMaterializeWorkspace => Some("source_materialization"),
        LabStagingPhase::MaterializeRuntime => Some("runtime_staging"),
        LabStagingPhase::HydrateDependencies => Some("dependency_hydration"),
        LabStagingPhase::DispatchRunner => Some("runner_dispatch"),
        LabStagingPhase::ObserveRunner => Some("runner_execution"),
        LabStagingPhase::Completed => None,
    }
}

fn record_checkpointed_lifecycle_phase(
    request: &LabStagingExecutionRequest,
    checkpoint: &LabStagingCheckpoint,
) -> Result<()> {
    let Some(phase) = lifecycle_phase_for_checkpoint(&checkpoint.phase) else {
        return Ok(());
    };
    homeboy_agents::agent_task_lifecycle::record_lab_offload_phase(
        &checkpoint.run_id,
        &checkpoint.runner_id,
        phase,
        checkpoint.workspace_id.as_deref(),
        None,
        Some(&request.durable_agent_task_plan),
    )?;
    Ok(())
}

#[derive(Clone, Default)]
pub struct LabStagingCancellationToken(Arc<std::sync::atomic::AtomicBool>);

impl LabStagingCancellationToken {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn cancel(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Total wait budget for a Lab staging poll loop when the durable agent-task
/// plan carries no absolute execution deadline at all. Legacy plans serialize
/// `execution_budget.deadline_unix_ms` as `None`, so this is the only bound
/// they get. It is deliberately generous — a remote runner job legitimately
/// runs for hours — because the purpose here is to stop an *infinite* spin,
/// not to second-guess a long build.
const LAB_STAGING_POLL_FALLBACK_BUDGET: Duration = Duration::from_secs(6 * 60 * 60);

// Source construction is not observation of a long-running provider job.
const LAB_SOURCE_MATERIALIZATION_FALLBACK_BUDGET: Duration = Duration::from_secs(20 * 60);
/// Workspace control checks cancellation before and after every child process
/// and on every 25 ms poll while one runs. Cancellation sources read the durable
/// store, so they are consulted at most this often; a request is still observed
/// within this interval, and once observed it is never forgotten.
const LAB_SOURCE_CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(500);

fn throttled_cancellation(
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    interval: Duration,
) -> Arc<dyn Fn() -> bool + Send + Sync> {
    let last = Mutex::new(None::<(Instant, bool)>);
    Arc::new(move || {
        let mut last = last.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((at, answer)) = *last {
            if answer || at.elapsed() < interval {
                return answer;
            }
        }
        let answer = cancelled();
        *last = Some((Instant::now(), answer));
        answer
    })
}

/// Floor applied to a plan-derived budget. When the plan deadline has already
/// expired the remote job is being torn down anyway, and the useful thing to do
/// is observe its terminal transition rather than abandon a job that is one
/// poll away from finishing. This keeps that grace bounded.
const LAB_STAGING_POLL_MIN_BUDGET: Duration = Duration::from_secs(30);

/// Construction admits new effects, so it gets no observation-only expiry
/// grace. Translate the absolute lifecycle budget once; every workspace shares
/// that same monotonic deadline, including additional runtime roots.
pub(crate) fn workspace_stage_control(
    plan: Option<&homeboy_agents::agent_task_scheduler::AgentTaskPlan>,
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
) -> crate::workspace::WorkspaceControl {
    let now = now_unix_ms();
    let remaining = plan
        .and_then(|plan| {
            plan.options
                .execution_budget
                .remaining_deadline_ms(now)
                .or_else(|| {
                    plan.tasks
                        .iter()
                        .filter_map(|task| task.limits.execution_deadline_unix_ms)
                        .min()
                        .map(|deadline| deadline.saturating_sub(now))
                })
        })
        .map(Duration::from_millis)
        .unwrap_or(LAB_SOURCE_MATERIALIZATION_FALLBACK_BUDGET);
    crate::workspace::WorkspaceControl::new(
        homeboy_core::cooperative_control::CooperativeControl::new(
            Instant::now() + remaining,
            throttled_cancellation(cancelled, LAB_SOURCE_CANCELLATION_POLL_INTERVAL),
        ),
    )
}

/// First backoff step. Matches the flat 200ms these loops used before bounding,
/// so a job that settles immediately is observed just as fast as it was.
const LAB_STAGING_POLL_INITIAL_BACKOFF: Duration = Duration::from_millis(200);

/// Ceiling for exponential backoff. Caps a permanently-failing poll at roughly
/// 0.2 requests/second instead of the 5/second an unbounded flat 200ms sleep
/// produced.
const LAB_STAGING_POLL_MAX_BACKOFF: Duration = Duration::from_secs(5);

use homeboy_engine_primitives::now_ms as now_unix_ms;

/// Remaining wall-clock budget for polling on behalf of `request`.
///
/// The authoritative source is the durable agent-task plan's execution budget:
/// `deadline_unix_ms` is documented as the absolute instant "at which the
/// entire task lifecycle must stop ... not reset for retries, provider
/// rotation, or a remote runner handoff". A Lab staging observation *is* that
/// remote runner handoff, so the controller must not outlive it.
///
/// Per-task `limits.execution_deadline_unix_ms` is the same value propagated by
/// the scheduler; it is consulted as a fallback so a plan whose `options` were
/// stripped in transit still yields a real budget. Per-attempt `timeout_ms` is
/// deliberately *not* used — it bounds a single provider attempt, not the whole
/// remote job, and treating it as a poll budget would abandon jobs that are
/// still legitimately running.
fn staging_poll_budget(request: &LabStagingExecutionRequest) -> Duration {
    let now = now_unix_ms();
    let plan = &request.durable_agent_task_plan;
    let remaining_ms = plan
        .options
        .execution_budget
        .remaining_deadline_ms(now)
        .or_else(|| {
            plan.tasks
                .iter()
                .filter_map(|task| task.limits.execution_deadline_unix_ms)
                .max()
                .map(|deadline| deadline.saturating_sub(now))
        });
    match remaining_ms {
        Some(remaining) => Duration::from_millis(remaining).max(LAB_STAGING_POLL_MIN_BUDGET),
        None => LAB_STAGING_POLL_FALLBACK_BUDGET,
    }
}

/// Sleep up to `interval`, waking early if cancellation is observed.
///
/// Returns `true` when cancellation was seen. The slicing lives in
/// [`crate::cancellable_sleep`]; backoff grows the *total* wait between polls,
/// but cancellation is still observed at a fixed slice granularity, so growing
/// backoff cannot regress cancellation latency.
fn sleep_unless_cancelled(
    interval: Duration,
    cancellation: Option<&LabStagingCancellationToken>,
) -> bool {
    crate::cancellable_sleep::sleep_unless_cancelled(interval, || {
        cancellation.is_some_and(LabStagingCancellationToken::is_cancelled)
    })
}

/// Bounded wait through transient substrate refusals inside one staging
/// phase. It restarts whenever a phase completes.
#[derive(Default)]
struct SubstrateWait {
    started: Option<std::time::Instant>,
    backoff: Option<Duration>,
}

impl SubstrateWait {
    /// Sleep and return true when `error` is a transient substrate refusal
    /// still inside the wait deadline; false means the caller fails.
    fn defer(&mut self, error: &Error, cancellation: &LabStagingCancellationToken) -> bool {
        use homeboy_core::admission_verdict::AdmissionVerdict;
        use homeboy_core::substrate_wait::SUBSTRATE_WAIT_DEADLINE;
        let started = *self.started.get_or_insert_with(std::time::Instant::now);
        let remaining = SUBSTRATE_WAIT_DEADLINE.saturating_sub(started.elapsed());
        if cancellation.is_cancelled()
            || remaining.is_zero()
            || !AdmissionVerdict::for_error(error).is_wait()
        {
            return false;
        }
        let backoff = self
            .backoff
            .unwrap_or(LAB_STAGING_SUBSTRATE_INITIAL_BACKOFF)
            .min(remaining);
        homeboy_core::log_status!(
            "wait",
            "Lab staging: {} — retrying in {}s (waited {}s)",
            error.message,
            backoff.as_secs(),
            started.elapsed().as_secs()
        );
        let _wait = homeboy_core::substrate_wait::admission_wait_guard(error);
        let wake = std::time::Instant::now() + backoff;
        while std::time::Instant::now() < wake && !cancellation.is_cancelled() {
            std::thread::sleep(
                wake.saturating_duration_since(std::time::Instant::now())
                    .min(Duration::from_millis(250)),
            );
        }
        self.backoff = Some(backoff.saturating_mul(2).min(Duration::from_secs(30)));
        !cancellation.is_cancelled()
    }
}

const LAB_STAGING_SUBSTRATE_INITIAL_BACKOFF: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(2)
};

fn next_staging_poll_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(LAB_STAGING_POLL_MAX_BACKOFF)
}

/// Terminal error for a poll loop that burned its whole budget.
///
/// Classified retryable: exhausting the budget says nothing about whether the
/// underlying condition is permanent, and the remote job may well still be in
/// flight, so the caller's own retry policy — not this loop — decides what
/// happens next.
fn staging_poll_deadline_error(
    waiting_for: &str,
    runner_job_id: &str,
    waited: Duration,
    budget: Duration,
    last_error: Option<&Error>,
) -> Error {
    let mut error = Error::new(
        homeboy_core::error::ErrorCode::InternalUnexpected,
        format!(
            "Lab staging gave up waiting for {waiting_for} on runner job `{runner_job_id}` after {:.1}s (budget {:.1}s)",
            waited.as_secs_f64(),
            budget.as_secs_f64()
        ),
        json!({
            "lab_staging_poll_timeout": {
                "waiting_for": waiting_for,
                "runner_job_id": runner_job_id,
                "waited_ms": waited.as_millis() as u64,
                "budget_ms": budget.as_millis() as u64,
                "last_error": last_error.map(|error| error.message.clone()),
            },
        }),
    );
    error.retryable = Some(true);
    error.with_hint(format!(
        "The remote job may still be running. Inspect it with `homeboy runner job logs <runner-id> {runner_job_id}` before re-dispatching."
    ))
}

/// Lab's narrow execution seam. Its production implementation will call the
/// existing offload stages; the durable driver owns only lifecycle mechanics.
pub(crate) trait LabStagingExecutionAdapter: Send + Sync {
    fn execute(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: LabStagingCheckpoint,
        cancellation: LabStagingCancellationToken,
        job: ControllerJobHandle,
    ) -> Result<LabStagingCheckpoint>;
    fn resume(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: LabStagingCheckpoint,
        cancellation: LabStagingCancellationToken,
        job: ControllerJobHandle,
    ) -> Result<LabStagingCheckpoint> {
        self.execute(request, checkpoint, cancellation, job)
    }
    /// Must prove all owned work, including a final runner job when present,
    /// has stopped before returning successfully.
    fn cancel(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<()>;
}

/// Side-effect boundary for durable Lab staging. The production implementation
/// will delegate each operation to the corresponding synchronous Lab stage;
/// keeping this narrow makes recovery execute only the incomplete operation.
trait LabStagingStageOperations: Send + Sync {
    fn validate_recorded_identities(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<()>;
    /// Reconcile an effect after its intent was persisted but before its
    /// receipt/checkpoint was durably recorded. A stage's receipt is installed
    /// atomically as its final step, so it is the completion commit point:
    /// `None` proves no completion and callers re-execute the one declared
    /// operation; a present receipt must validate or recovery fails closed.
    fn recover_stage(
        &self,
        _request: &LabStagingExecutionRequest,
        _checkpoint: &LabStagingCheckpoint,
        _intent: &LabStagingStageIntent,
    ) -> Result<Option<LabStagingStageEffect>> {
        Ok(None)
    }
    /// This must run immediately before the first workspace side effect. It
    /// returns the pre-dispatch evidence persisted with the workspace receipt.
    fn validate_handoff_identity(
        &self,
        _request: &LabStagingExecutionRequest,
    ) -> Result<Option<LabHandoffHomeboyIdentity>> {
        Ok(None)
    }
    fn materialize_workspace(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        handoff_identity: Option<LabHandoffHomeboyIdentity>,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<(String, String)>;
    fn materialize_runtime(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<String>;
    fn hydrate_dependencies(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<String>;
    fn dispatch_runner(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<String>;
    fn observe_runner(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        runner_job_id: &str,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<()>;
    fn recover_admitted_runner_job(
        &self,
        request: &LabStagingExecutionRequest,
    ) -> Result<Option<String>>;
    fn cancel_active_staging_jobs(&self, request: &LabStagingExecutionRequest) -> Result<usize>;
    fn prove_no_runner_admission(&self, request: &LabStagingExecutionRequest) -> Result<()>;
    fn cancel_and_reconcile_runner_job(
        &self,
        request: &LabStagingExecutionRequest,
        runner_job_id: &str,
    ) -> Result<()>;
}

#[derive(Debug)]
enum LabStagingStageEffect {
    Workspace(String, String),
    Runtime(String),
    Hydration(String),
    Dispatch(String),
    Observe,
}

/// Production implementation of the durable staging boundaries. Each remote
/// effect persists an immutable receipt before the next phase can begin.
struct ProductionLabStagingOperations;

impl ProductionLabStagingOperations {
    /// Validate the immutable handoff binding immediately before the first
    /// workspace side effect. An explicit convergence policy may refresh an
    /// idle Direct SSH runner, but recovery never authorizes a downgrade.
    fn validate_handoff_homeboy_identity(
        request: &LabStagingExecutionRequest,
    ) -> Result<Option<LabHandoffHomeboyIdentity>> {
        let requested = request.recipe.required_homeboy_build_identity.as_str();
        // Convergence returns only a transport-checked, identity-ready observation.
        let converged = converge_lab_handoff_runtime(
            &request.recipe.runner_id,
            request.recipe.tunnel_mode.clone(),
            requested,
        )?;
        let daemon = converged
            .status
            .session
            .as_ref()
            .and_then(|session| session.homeboy_build_identity.clone());
        let configured = converged.configured_build_identity;
        let compatibility = if configured
            .as_deref()
            .is_some_and(|identity| homeboy_core::build_identity::same_build(identity, requested))
        {
            RuntimeSetCompatibility::Exact
        } else {
            RuntimeSetCompatibility::ContractCompatible
        };
        Ok(Some(LabHandoffHomeboyIdentity {
            controller_build_identity: Some(homeboy_product_identity::build_identity().display),
            latest_allowed_stable: homeboy_upgrade::upgrade::update_check::latest_allowed_stable()
                .map(|stable| stable.version),
            requested_build_identity: requested.to_string(),
            configured_command_build_identity: configured
                .clone()
                .expect("checked configured identity"),
            daemon_build_identity: daemon,
            executed_command_build_identity: None,
            compatibility,
        }))
    }

    fn durable_workspace(
        request: &LabStagingExecutionRequest,
    ) -> Result<homeboy_agents::agent_task_lifecycle::PrivateRunAttachment<DurableLabWorkspaceStage>>
    {
        homeboy_agents::agent_task_lifecycle::load_private_run_attachment(
            &request.recipe.run_id,
            DURABLE_LAB_WORKSPACE_STAGE_ATTACHMENT_KIND,
        )
    }

    fn durable_runtime(
        request: &LabStagingExecutionRequest,
    ) -> Result<homeboy_agents::agent_task_lifecycle::PrivateRunAttachment<DurableLabRuntimeStage>>
    {
        homeboy_agents::agent_task_lifecycle::load_private_run_attachment(
            &request.recipe.run_id,
            DURABLE_LAB_RUNTIME_STAGE_ATTACHMENT_KIND,
        )
    }

    fn durable_hydration(
        request: &LabStagingExecutionRequest,
    ) -> Result<homeboy_agents::agent_task_lifecycle::PrivateRunAttachment<DurableLabHydrationStage>>
    {
        homeboy_agents::agent_task_lifecycle::load_private_run_attachment(
            &request.recipe.run_id,
            DURABLE_LAB_HYDRATION_STAGE_ATTACHMENT_KIND,
        )
    }

    /// The lifecycle's accepted identity is authoritative once daemon admission
    /// has completed. A controller crash can occur after that atomic bind but
    /// before this staging receipt is written; rebuild the receipt from the
    /// immutable stage attachments instead of submitting the provider again.
    fn recover_dispatch_receipt(
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<Option<DurableLabDispatchReceipt>> {
        if let Ok(receipt) = homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
            DurableLabDispatchReceipt,
        >(
            &request.recipe.run_id,
            DURABLE_LAB_DISPATCH_RECEIPT_ATTACHMENT_KIND,
        ) {
            receipt.payload.validate(request, checkpoint)?;
            return Ok(Some(receipt.payload));
        }
        let Some(identity) =
            homeboy_agents::agent_task_lifecycle::accepted_lab_runner_job_identity(
                &request.recipe.run_id,
            )?
        else {
            return Ok(None);
        };
        if identity.run_id != request.recipe.run_id
            || identity.runner_id != request.recipe.runner_id
        {
            return Err(Error::validation_invalid_argument(
                "runner_job_identity",
                "accepted Lab runner identity does not match its staging recipe",
                Some(identity.describe()),
                None,
            ));
        }
        let workspace = Self::durable_workspace(request)?;
        let runtime = Self::durable_runtime(request)?;
        let hydration = Self::durable_hydration(request)?;
        let remote_command =
            serde_json::from_value(runtime.payload.output.get("command").cloned().ok_or_else(
                || Error::internal_unexpected("durable runtime has no final command"),
            )?)
            .map_err(|_| {
                Error::validation_invalid_argument(
                    "durable_runtime_stage",
                    "Lab staging final command is invalid",
                    None,
                    None,
                )
            })?;
        let receipt = DurableLabDispatchReceipt {
            schema: "homeboy/durable-lab-dispatch-receipt/v1".to_string(),
            run_id: request.recipe.run_id.clone(),
            runner_id: request.recipe.runner_id.clone(),
            recipe_digest: canonical_digest(&request.recipe)?,
            workspace_attachment_digest: workspace.payload_digest,
            runtime_attachment_digest: runtime.payload_digest,
            hydration_attachment_digest: hydration.payload_digest,
            // Lease and reservation evidence authorize submission only. The
            // accepted lifecycle identity is the recovery authority.
            daemon_lease_id: None,
            reservation_job_id: None,
            runner_job_id: identity.runner_job_id,
            remote_workspace: workspace.payload.remote_cwd,
            remote_command,
            workload_identity: canonical_digest(&hydration.payload.hydration_metadata)?,
            homeboy_handoff_execution_evidence: None,
        };
        receipt.validate(request, checkpoint)?;
        homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
            &request.recipe.run_id,
            DURABLE_LAB_DISPATCH_RECEIPT_ATTACHMENT_KIND,
            &receipt,
        )?;
        Ok(Some(receipt))
    }

    fn cancellation_error() -> Error {
        Error::internal_unexpected("Lab staging was cancelled during runtime materialization")
    }

    fn check_cancelled(cancellation: &LabStagingCancellationToken) -> Result<()> {
        (!cancellation.is_cancelled())
            .then_some(())
            .ok_or_else(Self::cancellation_error)
    }

    fn status_for_recipe_transport(
        request: &LabStagingExecutionRequest,
    ) -> Result<crate::RunnerStatusReport> {
        let status = crate::status_for_admission(&request.recipe.runner_id)?;
        let session = status.session.as_ref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "runner",
                "durable Lab staging requires an accepted runner session",
                Some(request.recipe.runner_id.clone()),
                None,
            )
        })?;
        if session.mode != request.recipe.tunnel_mode {
            return Err(Error::validation_invalid_argument(
                "runner",
                format!(
                    "durable Lab staging recipe requires `{}` transport, but the current session is `{}`",
                    request.recipe.tunnel_mode.metadata_value(),
                    session.mode.metadata_value(),
                ),
                Some(request.recipe.runner_id.clone()),
                None,
            ));
        }
        Ok(status)
    }

    fn observe_runner_job_until_terminal(
        request: &LabStagingExecutionRequest,
        runner_job_id: &str,
        cancellation: Option<&LabStagingCancellationToken>,
    ) -> Result<homeboy_core::api_jobs::RunnerJobLogSnapshot> {
        let cancelled = || cancellation.is_some_and(LabStagingCancellationToken::is_cancelled);
        let observed = crate::execution::observe_daemon_job_until_terminal(
            &request.recipe.runner_id,
            runner_job_id,
            staging_poll_budget(request),
            &cancelled,
        )
        .map_err(|error| {
            if error.details.get("http_status").and_then(Value::as_u64) == Some(404) {
                let mut gone = Error::internal_unexpected(format!(
                    "Lab staging runner job `{runner_job_id}` is gone; retry the Cook"
                ))
                .with_retryable(true);
                gone.details = json!({"http_status": 404});
                gone
            } else {
                error
            }
        })?;
        Ok(homeboy_core::api_jobs::RunnerJobLogSnapshot {
            job: observed.job,
            events: observed.events,
        })
    }

    fn ambiguous_intent(stage: &str) -> Error {
        Error::validation_invalid_argument(
            "checkpoint.stage_intent",
            format!("Lab staging {stage} intent has no authoritative completion receipt; recovery is ambiguous and fails closed"),
            None,
            None,
        )
    }
}

impl LabStagingStageOperations for ProductionLabStagingOperations {
    fn validate_recorded_identities(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<()> {
        Self::status_for_recipe_transport(request)?;
        if checkpoint.phase == LabStagingPhase::AcceptedMaterializeWorkspace {
            return Ok(());
        }
        // Once the checkpoint has passed workspace materialization, its recorded
        // workspace is authoritative; missing or tampered attachments fail closed.
        Self::durable_workspace(request)?
            .payload
            .validate(request, checkpoint)?;
        if checkpoint.runtime_id.is_some() {
            Self::durable_runtime(request)?
                .payload
                .validate(request, checkpoint)?;
        }
        if checkpoint.hydration_id.is_some() {
            let workspace = Self::durable_workspace(request)?.payload;
            let runtime = Self::durable_runtime(request)?.payload;
            Self::durable_hydration(request)?
                .payload
                .validate(request, checkpoint, &workspace, &runtime)?;
        }
        if checkpoint.final_runner_job_id.is_some() {
            Self::recover_dispatch_receipt(request, checkpoint)?
                .ok_or_else(|| Self::ambiguous_intent("dispatch"))?;
        }
        if checkpoint.phase == LabStagingPhase::Completed {
            homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
                DurableLabTerminalReceipt,
            >(
                &request.recipe.run_id,
                DURABLE_LAB_TERMINAL_RECEIPT_ATTACHMENT_KIND,
            )?
            .payload
            .validate(request, checkpoint)?;
        }
        Ok(())
    }

    fn recover_stage(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        intent: &LabStagingStageIntent,
    ) -> Result<Option<LabStagingStageEffect>> {
        if intent.stage != checkpoint.phase
            || intent.operation_id != checkpoint.operation_id_for_phase()
        {
            return Err(Error::validation_invalid_argument(
                "checkpoint.stage_intent",
                "Lab staging recovery intent does not match the incomplete operation",
                None,
                None,
            ));
        }
        match checkpoint.phase {
            LabStagingPhase::AcceptedMaterializeWorkspace => {
                let Some(workspace) =
                    homeboy_agents::agent_task_lifecycle::try_load_private_run_attachment::<
                        DurableLabWorkspaceStage,
                    >(
                        &request.recipe.run_id,
                        DURABLE_LAB_WORKSPACE_STAGE_ATTACHMENT_KIND,
                    )?
                else {
                    return Ok(None);
                };
                let mut completed = checkpoint.clone();
                completed.phase = LabStagingPhase::MaterializeRuntime;
                completed.stage_intent = None;
                completed.source_snapshot_id = Some(workspace.payload.source_snapshot_id.clone());
                completed.workspace_id = Some(workspace.payload.workspace_id.clone());
                workspace.payload.validate(request, &completed)?;
                Ok(Some(LabStagingStageEffect::Workspace(
                    workspace.payload.source_snapshot_id,
                    workspace.payload.workspace_id,
                )))
            }
            LabStagingPhase::MaterializeRuntime => {
                let Some(runtime) =
                    homeboy_agents::agent_task_lifecycle::try_load_private_run_attachment::<
                        DurableLabRuntimeStage,
                    >(
                        &request.recipe.run_id,
                        DURABLE_LAB_RUNTIME_STAGE_ATTACHMENT_KIND,
                    )?
                else {
                    return Ok(None);
                };
                let mut completed = checkpoint.clone();
                completed.phase = LabStagingPhase::HydrateDependencies;
                completed.stage_intent = None;
                completed.runtime_id = Some(runtime.payload.runtime_id.clone());
                runtime.payload.validate(request, &completed)?;
                Ok(Some(LabStagingStageEffect::Runtime(
                    runtime.payload.runtime_id,
                )))
            }
            LabStagingPhase::HydrateDependencies => {
                let Some(hydration) =
                    homeboy_agents::agent_task_lifecycle::try_load_private_run_attachment::<
                        DurableLabHydrationStage,
                    >(
                        &request.recipe.run_id,
                        DURABLE_LAB_HYDRATION_STAGE_ATTACHMENT_KIND,
                    )?
                else {
                    return Ok(None);
                };
                let workspace = Self::durable_workspace(request)?.payload;
                let runtime = Self::durable_runtime(request)?.payload;
                let mut completed = checkpoint.clone();
                completed.phase = LabStagingPhase::DispatchRunner;
                completed.stage_intent = None;
                completed.hydration_id = Some(hydration.payload.hydration_id.clone());
                hydration
                    .payload
                    .validate(request, &completed, &workspace, &runtime)?;
                Ok(Some(LabStagingStageEffect::Hydration(
                    hydration.payload.hydration_id,
                )))
            }
            LabStagingPhase::DispatchRunner => {
                // Without a receipt or an accepted runner identity, no job
                // was bound to this run (#17830). Submission is keyed on the
                // immutable run id, so re-dispatch either submits the job or
                // the daemon replays the one it already accepted.
                let Some(dispatch) = Self::recover_dispatch_receipt(request, checkpoint)? else {
                    return Ok(None);
                };
                let mut completed = checkpoint.clone();
                completed.phase = LabStagingPhase::ObserveRunner;
                completed.stage_intent = None;
                completed.final_runner_job_id = Some(dispatch.runner_job_id.clone());
                dispatch.validate(request, &completed)?;
                Ok(Some(LabStagingStageEffect::Dispatch(
                    dispatch.runner_job_id,
                )))
            }
            LabStagingPhase::ObserveRunner => {
                // Observation is read-only polling of the recorded runner job,
                // so an unreceipted intent (a controller restart mid-poll) is
                // re-observed rather than treated as ambiguous.
                let Some(terminal) =
                    homeboy_agents::agent_task_lifecycle::try_load_private_run_attachment::<
                        DurableLabTerminalReceipt,
                    >(
                        &request.recipe.run_id,
                        DURABLE_LAB_TERMINAL_RECEIPT_ATTACHMENT_KIND,
                    )?
                else {
                    return Ok(None);
                };
                let mut completed = checkpoint.clone();
                completed.phase = LabStagingPhase::Completed;
                completed.stage_intent = None;
                terminal.payload.validate(request, &completed)?;
                homeboy_agents::agent_task_lifecycle::reconcile_terminal_cook_provider_result(
                    &request.recipe.run_id,
                )?;
                Ok(Some(LabStagingStageEffect::Observe))
            }
            LabStagingPhase::Completed => Ok(Some(LabStagingStageEffect::Observe)),
        }
    }

    fn validate_handoff_identity(
        &self,
        request: &LabStagingExecutionRequest,
    ) -> Result<Option<LabHandoffHomeboyIdentity>> {
        Self::validate_handoff_homeboy_identity(request)
    }

    fn materialize_workspace(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        homeboy_handoff_identity: Option<LabHandoffHomeboyIdentity>,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<(String, String)> {
        if checkpoint.phase != LabStagingPhase::AcceptedMaterializeWorkspace {
            return Err(Error::internal_unexpected(
                "Lab staging refused to re-materialize a recorded workspace",
            ));
        }
        let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::current();
        timer.time("stage.lab.source_materialization.attachment_check", || {
            if Self::durable_workspace(request).is_ok() {
                return Err(Error::validation_invalid_argument("durable_workspace_stage", "Lab staging already has a durable workspace attachment but no completed checkpoint", None, None));
            }
            Ok(())
        })?;
        let source_path = request.recipe.source_path.as_deref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "source_path",
                "Durable Lab workspace staging requires the recorded source path",
                None,
                None,
            )
        })?;
        if request.recipe.command.workspace_mode_policy == LabWorkspaceModePolicy::RunnerResident {
            return Err(Error::validation_invalid_argument(
                "workspace_mode_policy",
                "Runner-resident Lab commands are not implemented by durable workspace staging",
                None,
                None,
            ));
        }
        let offload_request = LabOffloadRequest {
            placement_decision: request.recipe.placement_decision.clone(),
            command: None,
            normalized_args: &request.recipe.normalized_args,
            explicit_runner: Some(&request.recipe.runner_id),
            placement: request.recipe.placement,
            allow_local_fallback: request.recipe.allow_local_fallback,
            allow_dirty_lab_workspace: request.recipe.allow_dirty_lab_workspace,
            skip_deps_hydration: request.recipe.skip_deps_hydration,
            delete_workspace_on_failure: request.recipe.delete_workspace_on_failure,
            capture_patch: request.recipe.capture_patch,
            mutation_flag: request.recipe.mutation_flag.as_deref(),
            placement_outcome_target: Some(
                homeboy_core::lab_routing::ExecutionPlacementOutcomeTarget::AgentTaskLifecycle {
                    run_id: &request.recipe.run_id,
                },
            ),
            detach_after_handoff: request.recipe.detach_after_handoff,
            output_file_requested: request.recipe.output_file_requested,
            read_only_polling: request.recipe.read_only_polling,
            local_output_file: None,
            durable_agent_task_plan: Some(&request.durable_agent_task_plan),
            durable_run_id: Some(&request.recipe.run_id),
            source_path: Some(source_path),
            expected_source_snapshot_identity: request
                .recipe
                .expected_source_snapshot_identity
                .as_deref(),
            verified_cook_baseline: request.recipe.verified_cook_baseline.as_ref(),
            require_controller_git_bundle: request.recipe.require_controller_git_bundle,
            job_overrides: homeboy_core::lab_offload::LabJobOverrides {
                env: request.recipe.job_override_env.clone(),
                secret_env_names: request.recipe.secret_env_names.clone(),
                workspace_root: request.recipe.workspace_root.clone(),
            },
        };
        let workspace_root = offload_request.job_overrides.workspace_root.as_deref();
        let token = cancellation.clone();
        let control = workspace_stage_control(
            Some(&request.durable_agent_task_plan),
            Arc::new(move || token.is_cancelled()),
        );
        let stage =
            crate::lab::offload::workspace_stage::prepare_lab_offload_workspace_stage_controlled(
                &offload_request,
                request.recipe.command.clone(),
                crate::lab_plan::base_lab_plan(None),
                &request.recipe.runner_id,
                source_path,
                request.recipe.review_subdirectory.as_deref(),
                &["homeboy".to_string()],
                workspace_root,
                Some(request.recipe.run_id.clone()),
                &request.recipe.normalized_args,
                Some(&request.recipe.run_id),
                &control,
            )?;
        timer.time(
            "stage.lab.source_materialization.durable_attachment",
            || {
                let workspace_mapping =
                    serde_json::to_value(&stage.workspace_mapping).map_err(|error| {
                        Error::internal_json(
                            error.to_string(),
                            Some("serialize durable Lab workspace mapping".to_string()),
                        )
                    })?;
                let mut lab_metadata = crate::lab_offload_metadata_with_workspace_mapping(
                    &stage.plan,
                    "durable_controller",
                    Some(&request.recipe.runner_id),
                    Some(request.recipe.tunnel_mode.metadata_value()),
                    "offloaded",
                    Some(&stage.remote_cwd),
                    None,
                    Some(&workspace_mapping),
                );
                crate::lab::offload::attach_lab_workspace_metadata(
                    &mut lab_metadata,
                    crate::lab::offload::LabWorkspaceMetadataInputs {
                        source_snapshot: &stage.source_snapshot,
                        workspace_snapshots: &stage.workspace_snapshots,
                        legacy_path_materialization_plan: &stage.path_materialization_plan,
                        primary_synced_workspace: &stage.synced,
                        extra_synced_workspaces: &stage.synced_extra_workspaces,
                    },
                )?;
                lab_metadata["workspace_cleanliness"] = json!({
                    "allow_dirty_lab_workspace": request.recipe.allow_dirty_lab_workspace,
                });
                crate::lab::offload::attach_verified_cook_baseline(
                    &mut lab_metadata,
                    request.recipe.verified_cook_baseline.as_ref(),
                );
                let mut projection =
                    crate::lab::offload::workspace_stage::durable_workspace_stage_projection(
                        &stage,
                    );
                projection["lab_dispatch_metadata"] = lab_metadata;
                projection["homeboy_handoff_identity"] =
                    serde_json::to_value(&homeboy_handoff_identity)
                        .unwrap_or(serde_json::Value::Null);
                let source_snapshot_id = projection
                    .pointer("/source_snapshot/workspace_snapshot_identity")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        Error::internal_unexpected(
                            "materialized Lab workspace did not report a source snapshot identity",
                        )
                    })?
                    .to_string();
                let remote_cwd = projection
                    .get("remote_cwd")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        Error::internal_unexpected(
                            "materialized Lab workspace did not report a remote cwd",
                        )
                    })?
                    .to_string();
                let durable = DurableLabWorkspaceStage {
                    schema: "homeboy/durable-lab-workspace-stage/v1".to_string(),
                    run_id: request.recipe.run_id.clone(),
                    runner_id: request.recipe.runner_id.clone(),
                    recipe_digest: canonical_digest(&request.recipe)?,
                    plan_digest: canonical_digest(&request.durable_agent_task_plan)?,
                    source_snapshot_id: source_snapshot_id.clone(),
                    workspace_id: remote_cwd.clone(),
                    remote_cwd,
                    homeboy_handoff_identity,
                    stage: projection,
                };
                durable.validate(request, checkpoint)?;
                // This must succeed before the driver records a completed checkpoint.
                homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
                    &request.recipe.run_id,
                    DURABLE_LAB_WORKSPACE_STAGE_ATTACHMENT_KIND,
                    &durable,
                )?;
                Ok((source_snapshot_id, durable.workspace_id))
            },
        )
    }

    fn materialize_runtime(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<String> {
        if checkpoint.phase != LabStagingPhase::MaterializeRuntime {
            return Err(Error::internal_unexpected(
                "Lab staging refused to re-materialize a recorded runtime",
            ));
        }
        if Self::durable_runtime(request).is_ok() {
            return Err(Error::validation_invalid_argument(
                "durable_runtime_stage",
                "Lab staging already has a durable runtime attachment but no completed checkpoint",
                None,
                None,
            ));
        }
        let workspace = Self::durable_workspace(request)?.payload;
        workspace.validate(request, checkpoint)?;
        Self::check_cancelled(cancellation)?;
        let field = |name: &str| {
            workspace.stage.get(name).cloned().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "durable_workspace_stage",
                    format!("Lab staging workspace state has no {name}"),
                    None,
                    None,
                )
            })
        };
        // Decode a required workspace-stage field into a typed value, mapping a
        // deserialization failure to a uniform tamper error. `invalid_message`
        // is the exact operator-facing message for the failure.
        fn decode_workspace_field<T: serde::de::DeserializeOwned>(
            value: Value,
            invalid_message: &'static str,
        ) -> Result<T> {
            serde_json::from_value(value).map_err(|_| {
                Error::validation_invalid_argument(
                    "durable_workspace_stage",
                    invalid_message,
                    None,
                    None,
                )
            })
        }
        let runtime_input: crate::lab::offload::DurableLabRuntimeWorkspaceInput =
            decode_workspace_field(
                field("runtime_input")?,
                "Lab staging runtime workspace input is invalid",
            )?;
        let changed_args: Vec<String> = decode_workspace_field(
            workspace
                .stage
                .pointer("/changed_since/args")
                .cloned()
                .ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "durable_workspace_stage",
                        "Lab staging workspace state has no changed arguments",
                        None,
                        None,
                    )
                })?,
            "Lab staging changed arguments are invalid",
        )?;
        let required_extensions: Vec<String> = decode_workspace_field(
            field("runner_required_extensions")?,
            "Lab staging required extensions are invalid",
        )?;
        let remapped_args: Vec<String> = decode_workspace_field(
            field("remapped_args")?,
            "Lab staging remapped arguments are invalid",
        )?;
        let command: Vec<String> =
            decode_workspace_field(field("command")?, "Lab staging command is invalid")?;
        let remote_command: Vec<String> = decode_workspace_field(
            field("remote_command")?,
            "Lab staging remote command is invalid",
        )?;
        let plan: homeboy_core::plan::HomeboyPlan =
            decode_workspace_field(field("plan")?, "Lab staging plan is invalid")?;
        let runner = crate::load(&request.recipe.runner_id)?;
        let homeboy_path =
            crate::remote_runner_homeboy_path(&runner, "durable Lab runtime materialization")?;
        Self::check_cancelled(cancellation)?;
        let output = crate::lab::offload::materialize_lab_runtime(
            &runner,
            homeboy_path,
            &workspace.remote_cwd,
            &changed_args,
            &runtime_input.synced_local_path,
            &runtime_input.source_snapshot,
            &runtime_input.workspace_snapshot_identity,
            &required_extensions,
            plan,
            remapped_args,
            command,
            remote_command,
            || Self::check_cancelled(cancellation),
        )?;
        Self::check_cancelled(cancellation)?;
        let runtime_id = format!("runtime:workspace:{}", workspace.workspace_id);
        let durable = DurableLabRuntimeStage {
            schema: "homeboy/durable-lab-runtime-stage/v1".to_string(),
            run_id: request.recipe.run_id.clone(),
            runner_id: request.recipe.runner_id.clone(),
            recipe_digest: canonical_digest(&request.recipe)?,
            plan_digest: canonical_digest(&request.durable_agent_task_plan)?,
            workspace_id: workspace.workspace_id,
            runtime_id: runtime_id.clone(),
            output: serde_json::to_value(&output).map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("serialize durable Lab runtime state".to_string()),
                )
            })?,
        };
        durable.validate(request, checkpoint)?;
        homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
            &request.recipe.run_id,
            DURABLE_LAB_RUNTIME_STAGE_ATTACHMENT_KIND,
            &durable,
        )?;
        Ok(runtime_id)
    }
    fn hydrate_dependencies(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<String> {
        if checkpoint.phase != LabStagingPhase::HydrateDependencies {
            return Err(Error::internal_unexpected(
                "Lab staging refused to re-hydrate a recorded workspace",
            ));
        }
        if Self::durable_hydration(request).is_ok() {
            return Err(Error::validation_invalid_argument(
                "durable_hydration_stage",
                "Lab staging already has a durable hydration attachment but no completed checkpoint",
                None,
                None,
            ));
        }
        let workspace = Self::durable_workspace(request)?.payload;
        let runtime = Self::durable_runtime(request)?.payload;
        workspace.validate(request, checkpoint)?;
        runtime.validate(request, checkpoint)?;
        let local_path = workspace
            .stage
            .pointer("/runtime_input/synced_local_path")
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "durable_workspace_stage",
                    "Lab staging hydration requires the recorded local workspace path",
                    None,
                    None,
                )
            })?;
        let plan: homeboy_core::plan::HomeboyPlan =
            serde_json::from_value(runtime.output.get("plan").cloned().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "durable_runtime_stage",
                    "Lab staging hydration requires the recorded runtime plan",
                    None,
                    None,
                )
            })?)
            .map_err(|_| {
                Error::validation_invalid_argument(
                    "durable_runtime_stage",
                    "Lab staging recorded runtime plan is invalid",
                    None,
                    None,
                )
            })?;
        Self::check_cancelled(cancellation)?;
        let component_id =
            homeboy_agents::agent_task_service::cook_repository_identity_component_id(
                &request.durable_agent_task_plan,
            );
        let recorded =
            crate::lab::offload::hydrate_for_lab_workspace_exec_with_lifecycle_for_component(
                request.recipe.skip_deps_hydration,
                crate::lab::offload::cook_owns_dependency_setup(
                    &request.recipe.normalized_args,
                    Some(&request.durable_agent_task_plan),
                ),
                &request.recipe.runner_id,
                local_path,
                &workspace.remote_cwd,
                plan,
                Some(&request.recipe.run_id),
                component_id.as_deref(),
                workspace.review_subdirectory()?,
            )?;
        Self::check_cancelled(cancellation)?;
        let plan = serde_json::to_value(&recorded.hydration.plan).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize durable Lab hydration plan".to_string()),
            )
        })?;
        let hydration_record =
            serde_json::to_value(&recorded.hydration.record).map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("serialize durable Lab hydration record".to_string()),
                )
            })?;
        let hydration_metadata =
            crate::lab::offload::dependency_hydration_metadata(&recorded.hydration.record);
        let hydration_id = canonical_digest(&hydration_record)?;
        let durable = DurableLabHydrationStage {
            schema: "homeboy/durable-lab-hydration-stage/v1".to_string(),
            run_id: request.recipe.run_id.clone(),
            runner_id: request.recipe.runner_id.clone(),
            recipe_digest: canonical_digest(&request.recipe)?,
            plan_digest: canonical_digest(&request.durable_agent_task_plan)?,
            workspace_id: workspace.workspace_id.clone(),
            runtime_id: runtime.runtime_id.clone(),
            hydration_id: hydration_id.clone(),
            plan: plan.clone(),
            hydration_record,
            hydration_metadata,
            execution_ids: recorded.execution_ids,
            dispatch_inputs: json!({
                "workspace_stage": workspace.stage,
                "runtime_output": runtime.output,
                "plan": plan,
            }),
        };
        // The immutable receipt must exist before the checkpoint advances.
        homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
            &request.recipe.run_id,
            DURABLE_LAB_HYDRATION_STAGE_ATTACHMENT_KIND,
            &durable,
        )?;
        Ok(hydration_id)
    }
    fn dispatch_runner(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<String> {
        if checkpoint.phase != LabStagingPhase::DispatchRunner {
            return Err(Error::internal_unexpected(
                "Lab staging refused to re-dispatch a recorded runner job",
            ));
        }
        let workspace = Self::durable_workspace(request)?;
        let runtime = Self::durable_runtime(request)?;
        let hydration = Self::durable_hydration(request)?;
        workspace.payload.validate(request, checkpoint)?;
        runtime.payload.validate(request, checkpoint)?;
        hydration
            .payload
            .validate(request, checkpoint, &workspace.payload, &runtime.payload)?;
        let command: Vec<String> =
            serde_json::from_value(runtime.payload.output.get("command").cloned().ok_or_else(
                || Error::internal_unexpected("durable runtime has no final command"),
            )?)
            .map_err(|_| {
                Error::validation_invalid_argument(
                    "durable_runtime_stage",
                    "Lab staging final command is invalid",
                    None,
                    None,
                )
            })?;
        let source_snapshot = serde_json::from_value(
            workspace
                .payload
                .stage
                .get("source_snapshot")
                .cloned()
                .ok_or_else(|| {
                    Error::internal_unexpected("durable workspace has no source snapshot")
                })?,
        )
        .map_err(|_| {
            Error::validation_invalid_argument(
                "durable_workspace_stage",
                "Lab staging source snapshot is invalid",
                None,
                None,
            )
        })?;
        let path_materialization_plan: PathMaterializationPlan = serde_json::from_value(
            workspace
                .payload
                .stage
                .get("path_materialization_plan")
                .cloned()
                .ok_or_else(|| {
                    Error::internal_unexpected("durable workspace has no path materialization plan")
                })?,
        )
        .map_err(|_| {
            Error::validation_invalid_argument(
                "durable_workspace_stage",
                "Lab staging path materialization plan is invalid",
                None,
                None,
            )
        })?;
        let mut lab_metadata = workspace
            .payload
            .stage
            .get("lab_dispatch_metadata")
            .cloned()
            .ok_or_else(|| {
                Error::internal_unexpected("durable workspace has no Lab dispatch metadata")
            })?;
        lab_metadata["dependency_hydration"] = hydration.payload.hydration_metadata.clone();
        let runtime_env: Vec<(String, String)> = serde_json::from_value(
            runtime
                .payload
                .output
                .get("runtime_env")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )
        .map_err(|_| {
            Error::validation_invalid_argument(
                "durable_runtime_stage",
                "Lab staging runtime environment is invalid",
                None,
                None,
            )
        })?;
        let runner_status = Self::status_for_recipe_transport(request)?;
        let runner = crate::load(&request.recipe.runner_id)?;
        let session = runner_status.session.as_ref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "runner",
                "durable Lab dispatch requires its accepted runner session",
                Some(request.recipe.runner_id.clone()),
                None,
            )
        })?;
        Self::check_cancelled(cancellation)?;
        let local_url = session.local_url.as_deref().ok_or_else(|| {
            Error::internal_unexpected("durable Lab dispatch has no daemon endpoint")
        })?;
        let lease_id = session.remote_daemon_lease_id.as_deref().ok_or_else(|| {
            Error::internal_unexpected("durable Lab dispatch has no daemon lease")
        })?;
        let admission = crate::execution::reserve_daemon_admission(
            &request.recipe.runner_id,
            local_url,
            "lab.staging-dispatch",
            lease_id,
            Some(&request.recipe.run_id),
            homeboy_agents::agent_task_lifecycle::workspace_owner_registration_if_present(
                &request.recipe.run_id,
            )?,
        )?;
        let daemon_authority = admission.authority();
        daemon_authority.prove_server_owned_expiry_or_cancellation_authority()?;
        // The immutable execution bundle exists only once admission is known,
        // and must precede env derivation so oversized provenance can be
        // staged by reference instead of failing in `child_provenance_env`.
        let homeboy_path =
            crate::remote_runner_homeboy_path(&runner, "durable Lab dispatch")?.to_string();
        let verified_build_identity = runner_status
            .configured_job_binary_build_identity
            .clone()
            .or_else(|| {
                workspace
                    .payload
                    .homeboy_handoff_identity
                    .as_ref()
                    .map(|identity| identity.configured_command_build_identity.clone())
            });
        // The receipt keeps the recorded stage command; only the submitted argv
        // is pinned to the admitted executable that the bundle names.
        let mut dispatch_command = command.clone();
        if let Some(executable) = dispatch_command.first_mut() {
            *executable = homeboy_path.clone();
        }
        let execution_bundle = durable_execution_bundle(
            request,
            &workspace.payload.remote_cwd,
            &runtime.payload.output,
            &lab_metadata,
            DurableBundleExecutable {
                homeboy_path: &homeboy_path,
                verified_build_identity: verified_build_identity.as_deref(),
                dispatch_command: &dispatch_command,
            },
            (
                daemon_authority.daemon_lease_id(),
                daemon_authority.reservation_job_id(),
            ),
        );
        lab_metadata["execution_bundle"] = execution_bundle;
        let (secret_handoff, mut env) =
            durable_dispatch_env(request, &lab_metadata, runtime_env, &runtime.payload.output)?;
        if let Some(mailbox) = bind_cook_runner_mailbox(&request.recipe, session, None)? {
            env.insert(homeboy_core::provider_input::MAILBOX_ENV.into(), mailbox);
        }
        // Fail before submission, not mid-continuation, when the daemon would
        // refuse this job's provenance references (#18206).
        crate::execution::preflight_provenance_build_skew(
            &env,
            verified_build_identity.as_deref(),
            runner_status
                .daemon_freshness
                .as_ref()
                .and_then(|freshness| freshness.daemon_build_identity.as_deref()),
            &request.recipe.runner_id,
        )?;
        crate::lab::secrets::preflight_lab_secret_env_handoff(
            &request.recipe.runner_id,
            Some(&runner),
            &env,
            &secret_handoff,
        )?;
        crate::lab::secrets::preflight_agent_task_runner_secret_env_plan(
            &request.recipe.runner_id,
            &runner,
            &request.recipe.normalized_args,
            &env,
            &secret_handoff.secret_env_plan,
        )?;
        Self::check_cancelled(cancellation)?;
        let dispatch_timing = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .into_guard("stage.lab.provider_submission");
        let submitted = crate::exec_with_status_snapshot(
            &request.recipe.runner_id,
            crate::RunnerExecOptions {
                execution_context:
                    homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::local(
                        homeboy_path,
                    ),
                cwd: Some(workspace.payload.command_cwd()?),
                command: dispatch_command,
                env,
                secret_env_names: secret_handoff.secret_env_names.clone(),
                secret_env_plan: Some(secret_handoff.secret_env_plan),
                capture_patch: request.recipe.capture_patch,
                source_snapshot: Some(source_snapshot),
                path_materialization_plan: Some(path_materialization_plan),
                required_extensions: request.recipe.command.required_extensions.clone(),
                run_id: Some(request.recipe.run_id.clone()),
                detach_after_handoff: true,
                mirror_evidence: true,
                ..Default::default()
            },
            Some(runner_status),
        );
        // Daemon submissions are idempotent on the immutable run id. A dropped response is reconciled from active durable-job state.
        let (runner_job_id, handoff_execution_evidence) = match submitted {
            Ok((output, _)) => {
                let runner_job_id = output.job_id.clone().ok_or_else(|| {
                    Error::internal_unexpected(
                        "durable Lab acceptance returned no runner job identity",
                    )
                })?;
                let evidence = handoff_execution_evidence(&output, &runner_job_id);
                (runner_job_id, evidence)
            }
            Err(error) => crate::status(&request.recipe.runner_id)
                .ok()
                .and_then(|status| {
                    status
                        .active_runner_jobs
                        .into_iter()
                        .find(|job| job.durable_run_id.as_deref() == Some(&request.recipe.run_id))
                        .map(|job| job.job_id)
                })
                .map(|runner_job_id| (runner_job_id, None))
                .ok_or(error)?,
        };
        drop(dispatch_timing);
        // The admission reservation only authorizes submission. Once `/exec`
        // has accepted a runner job, that job is the authority: a renewal gap
        // while `/exec` was in flight is not a reason to cancel live work, so
        // record it and bind the accepted job for observation (#15265).
        if let Err(error) = daemon_authority.prove_server_owned_expiry_or_cancellation_authority() {
            homeboy_core::log_status!(
                "lab-staging",
                "runner job `{}` was accepted for `{}` after its admission renewal lapsed; keeping the accepted job: {}",
                runner_job_id,
                request.recipe.run_id,
                error.message
            );
        }
        if cancellation.is_cancelled() {
            self.cancel_and_reconcile_runner_job(request, &runner_job_id)?;
            return Err(Self::cancellation_error());
        }
        // Lifecycle is bound before the receipt and controller checkpoint expose
        // the accepted job to recovery.
        homeboy_agents::agent_task_lifecycle::bind_accepted_lab_runner_job(
            &homeboy_core::lab_contract::RunnerJobIdentity::new(
                &request.recipe.run_id,
                &request.recipe.runner_id,
                &runner_job_id,
            ),
            &workspace.payload.remote_cwd,
            &command,
        )?;
        let receipt = DurableLabDispatchReceipt {
            schema: "homeboy/durable-lab-dispatch-receipt/v1".to_string(),
            run_id: request.recipe.run_id.clone(),
            runner_id: request.recipe.runner_id.clone(),
            recipe_digest: canonical_digest(&request.recipe)?,
            workspace_attachment_digest: workspace.payload_digest,
            runtime_attachment_digest: runtime.payload_digest,
            hydration_attachment_digest: hydration.payload_digest,
            daemon_lease_id: Some(daemon_authority.daemon_lease_id().to_string()),
            reservation_job_id: Some(daemon_authority.reservation_job_id().to_string()),
            runner_job_id: runner_job_id.clone(),
            remote_workspace: workspace.payload.remote_cwd,
            remote_command: command,
            workload_identity: canonical_digest(&hydration.payload.hydration_metadata)?,
            homeboy_handoff_execution_evidence: handoff_execution_evidence,
        };
        receipt.validate(request, checkpoint)?;
        homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
            &request.recipe.run_id,
            DURABLE_LAB_DISPATCH_RECEIPT_ATTACHMENT_KIND,
            &receipt,
        )?;
        drop(admission);
        Ok(runner_job_id)
    }
    fn observe_runner(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        runner_job_id: &str,
        cancellation: &LabStagingCancellationToken,
    ) -> Result<()> {
        let dispatch = homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
            DurableLabDispatchReceipt,
        >(
            &request.recipe.run_id,
            DURABLE_LAB_DISPATCH_RECEIPT_ATTACHMENT_KIND,
        )?;
        dispatch.payload.validate(request, checkpoint)?;
        if dispatch.payload.runner_job_id != runner_job_id {
            return Err(Error::validation_invalid_argument(
                "runner_job_id",
                "Lab staging observer job identity does not match its dispatch receipt",
                None,
                None,
            ));
        }
        // A completed receipt prevents runner redispatch. Both fresh observation
        // and receipt replay must still ensure controller-owned Cook completion.
        if let Some(receipt) =
            homeboy_agents::agent_task_lifecycle::try_load_private_run_attachment::<
                DurableLabTerminalReceipt,
            >(
                &request.recipe.run_id,
                DURABLE_LAB_TERMINAL_RECEIPT_ATTACHMENT_KIND,
            )?
        {
            receipt.payload.validate(request, checkpoint)?;
        } else {
            Self::check_cancelled(cancellation)?;
            let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::current();
            let observed = timer.time("stage.lab.wait_for_runner_job", || {
                Self::observe_runner_job_until_terminal(request, runner_job_id, Some(cancellation))
            })?;
            timer.time("stage.lab.sync_runner_result", || {
                homeboy_agents::agent_task_lifecycle::project_terminal_runner_result(
                    &request.recipe.run_id,
                    &observed,
                )
            })?;
            let receipt = DurableLabTerminalReceipt {
                schema: "homeboy/durable-lab-terminal-receipt/v1".to_string(),
                run_id: request.recipe.run_id.clone(),
                runner_id: request.recipe.runner_id.clone(),
                runner_job_id: runner_job_id.to_string(),
                status: observed.job.status.as_str().to_string(),
            };
            receipt.validate(request, checkpoint)?;
            homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
                &request.recipe.run_id,
                DURABLE_LAB_TERMINAL_RECEIPT_ATTACHMENT_KIND,
                &receipt,
            )?;
        }
        homeboy_engine_primitives::phase_timing::PhaseTimer::current().time(
            "stage.lab.reconcile_cook",
            || {
                homeboy_agents::agent_task_lifecycle::reconcile_terminal_cook_provider_result(
                    &request.recipe.run_id,
                )
            },
        )?;
        Ok(())
    }
    fn recover_admitted_runner_job(
        &self,
        request: &LabStagingExecutionRequest,
    ) -> Result<Option<String>> {
        let Some((runner_id, runner_job_id)) =
            homeboy_agents::agent_task_lifecycle::recorded_runner_job_identity(
                &request.recipe.run_id,
            )?
        else {
            return Ok(None);
        };
        if runner_id != request.recipe.runner_id {
            return Err(Error::validation_invalid_argument(
                "runner_id",
                "accepted Lab runner binding does not match its staging recipe",
                Some(runner_id),
                None,
            ));
        }
        Ok(Some(runner_job_id))
    }
    fn cancel_active_staging_jobs(&self, request: &LabStagingExecutionRequest) -> Result<usize> {
        let active_jobs = crate::status(&request.recipe.runner_id)?
            .active_runner_jobs
            .into_iter()
            .filter_map(|job| {
                job.durable_run_id.clone().and_then(|run_id| {
                    (run_id == request.recipe.run_id
                        || crate::lab::offload::is_hydration_execution_run_id(
                            &request.recipe.run_id,
                            &run_id,
                        ))
                    .then_some((job.job_id, run_id))
                })
            })
            .collect::<Vec<_>>();
        for (job_id, durable_run_id) in &active_jobs {
            if durable_run_id == &request.recipe.run_id {
                self.cancel_and_reconcile_runner_job(request, job_id)?;
                continue;
            }
            crate::execution::runner_job_cancel_projection(
                &request.recipe.runner_id,
                job_id,
                durable_run_id,
            )?;
            let observed = Self::observe_runner_job_until_terminal(request, job_id, None)?;
            if observed.job.status != homeboy_core::api_jobs::JobStatus::Cancelled {
                return Err(Error::internal_unexpected(format!(
                    "Lab staging child cancellation for runner job `{job_id}` was not authoritative: observed `{}`",
                    observed.job.status.as_str(),
                )));
            }
        }
        Ok(active_jobs.len())
    }
    fn prove_no_runner_admission(&self, request: &LabStagingExecutionRequest) -> Result<()> {
        let status = crate::status(&request.recipe.runner_id)?;
        if status
            .active_runner_jobs
            .into_iter()
            .any(|job| job.durable_run_id.as_deref() == Some(&request.recipe.run_id))
        {
            return Err(Error::internal_unexpected("Lab staging cancellation cannot prove the strict runner admission is absent or released"));
        }
        Ok(())
    }
    fn cancel_and_reconcile_runner_job(
        &self,
        request: &LabStagingExecutionRequest,
        runner_job_id: &str,
    ) -> Result<()> {
        let (job, _) = crate::execution::runner_job_cancel_projection(
            &request.recipe.runner_id,
            runner_job_id,
            &request.recipe.run_id,
        )?;
        let observed = Self::observe_runner_job_until_terminal(request, runner_job_id, None)?;
        if observed.job.status != homeboy_core::api_jobs::JobStatus::Cancelled {
            return Err(Error::internal_unexpected(format!(
                "Lab staging cancellation for runner job `{runner_job_id}` was not authoritative: observed `{}`",
                observed.job.status.as_str(),
            )));
        }
        homeboy_agents::agent_task_lifecycle::project_terminal_runner_result(
            &request.recipe.run_id,
            &homeboy_core::api_jobs::RunnerJobLogSnapshot {
                job: observed.job,
                events: observed.events,
            },
        )?;
        // `cancel-projection` may return an already terminal cancellation. Keep
        // the result consumed so future API changes cannot silently skip it.
        if !job.status.is_terminal() {
            return Err(Error::internal_unexpected(
                "runner cancellation response was not terminal",
            ));
        }
        Ok(())
    }
}

/// The executable the durable job is pinned to, with the identity verified for it.
struct DurableBundleExecutable<'a> {
    homeboy_path: &'a str,
    verified_build_identity: Option<&'a str>,
    dispatch_command: &'a [String],
}

/// Build the immutable execution bundle from durable stage facts and the
/// resolved direct-daemon admission `(daemon_lease_id, reservation_job_id)`.
fn durable_execution_bundle(
    request: &LabStagingExecutionRequest,
    remote_cwd: &str,
    runtime_output: &Value,
    lab_metadata: &Value,
    executable: DurableBundleExecutable<'_>,
    daemon: (&str, &str),
) -> Value {
    let runtime_field = |name: &str| runtime_output.get(name).cloned().unwrap_or(Value::Null);
    let runtime_str = |name: &str| {
        runtime_output
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
    };
    crate::execution_bundle::build(crate::execution_bundle::ExecutionBundleInputs {
        homeboy_path: executable.homeboy_path,
        verified_build_identity: executable.verified_build_identity,
        remote_cwd,
        daemon_lease_id: daemon.0,
        reservation_job_id: daemon.1,
        rig_registry_root: runtime_str("rig_registry_root"),
        rigs: runtime_field("synced_rigs"),
        extensions: runtime_field("extension_overlays"),
        extension_runtime_home: runtime_str("extension_runtime_home"),
        workspace_mapping: lab_metadata
            .get("workspace_mapping")
            .cloned()
            .unwrap_or(Value::Null),
        required_extensions: &request.recipe.command.required_extensions,
        requested_command: &request.recipe.normalized_args,
        executed_argv: executable.dispatch_command,
        runner_id: &request.recipe.runner_id,
    })
}

/// Derive the secret handoff and submitted environment from the staged facts.
/// `lab_metadata` must already carry the immutable `execution_bundle`: it is
/// both embedded in the offload metadata and re-asserted last, so neither a
/// job override nor an oversized-provenance reference can displace it.
fn durable_dispatch_env(
    request: &LabStagingExecutionRequest,
    lab_metadata: &Value,
    runtime_env: Vec<(String, String)>,
    runtime_output: &Value,
) -> Result<(
    crate::lab::secrets::LabSecretEnvHandoffPlan,
    HashMap<String, String>,
)> {
    let mut public_env = request.recipe.job_override_env.clone();
    public_env.extend(runtime_env);
    public_env.extend(crate::lab_env::build_lab_offload_env(lab_metadata));
    public_env.extend(durable_runtime_rig_registry_env(runtime_output));
    let mut secret_handoff = crate::lab::secrets::build_lab_secret_env_handoff_plan(
        &request.recipe.command.secret_env_sources,
        &request.recipe.normalized_args,
        public_env,
    )?;
    crate::lab::secrets::merge_agent_task_secret_env(
        &mut secret_handoff,
        &request.durable_agent_task_plan,
    );
    crate::lab::secrets::merge_managed_service_secret_env(
        &mut secret_handoff,
        Some(&request.durable_agent_task_plan),
    );
    let mut env = secret_handoff.env_delta.clone();
    env.insert(
        "HOMEBOY_RUNNER_PLACEMENT_RESOLVED".to_string(),
        "1".to_string(),
    );
    env.insert(
        homeboy_core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV.to_string(),
        request.recipe.runner_id.clone(),
    );
    // Reassert immutable authority after the untrusted per-job overrides.
    if let Some(bundle) = lab_metadata.get("execution_bundle") {
        crate::execution_bundle::apply_authority_env(&mut env, bundle);
    }
    Ok((secret_handoff, env))
}

fn durable_runtime_rig_registry_env(output: &Value) -> HashMap<String, String> {
    let root = output
        .get("rig_registry_root")
        .and_then(Value::as_str)
        .filter(|root| !root.trim().is_empty());
    crate::lab::offload::lab_rig_registry_env(root)
}

/// Executes the durable phase machine. It owns lifecycle mechanics only: the
/// supplied operations own materialization and runner transport.
struct StageExecutionAdapter {
    operations: Arc<dyn LabStagingStageOperations>,
}

impl StageExecutionAdapter {
    fn new(operations: Arc<dyn LabStagingStageOperations>) -> Self {
        Self { operations }
    }

    fn cancellation_error() -> Error {
        Error::internal_unexpected("Lab staging was cancelled before the next durable stage")
    }

    /// Retry a retryable observation failure until it succeeds, cancellation
    /// arrives, or `budget` is spent.
    ///
    /// Before bounding, a permanently-failing retryable observation — a daemon
    /// that keeps answering with malformed JSON, for instance — spun here at
    /// 5 requests/second forever, holding a controller-job worker slot and
    /// staging custody until an external cancel arrived. Backoff grows
    /// so a long outage is polled cheaply; the budget guarantees the loop ends.
    fn observe_runner_within_budget(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
        runner_job_id: &str,
        cancellation: &LabStagingCancellationToken,
        budget: Duration,
    ) -> Result<()> {
        let started = Instant::now();
        let deadline = started + budget;
        let mut backoff = LAB_STAGING_POLL_INITIAL_BACKOFF;
        loop {
            if cancellation.is_cancelled() {
                return Err(Self::cancellation_error());
            }
            match self
                .operations
                .observe_runner(request, checkpoint, runner_job_id, cancellation)
            {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.retryable == Some(true)
                        && error.details.get("http_status").and_then(Value::as_u64)
                            != Some(404) =>
                {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(staging_poll_deadline_error(
                            "a successful runner job observation",
                            runner_job_id,
                            started.elapsed(),
                            budget,
                            Some(&error),
                        ));
                    }
                    // Never sleep past the deadline, so the budget is honoured
                    // to within one observation rather than one backoff step.
                    let interval = backoff.min(deadline - now);
                    if sleep_unless_cancelled(interval, Some(cancellation)) {
                        return Err(Self::cancellation_error());
                    }
                    backoff = next_staging_poll_backoff(backoff);
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn execute_with_checkpoint<F>(
        &self,
        request: &LabStagingExecutionRequest,
        mut checkpoint: LabStagingCheckpoint,
        cancellation: &LabStagingCancellationToken,
        mut persist: F,
    ) -> Result<LabStagingCheckpoint>
    where
        F: FnMut(&LabStagingCheckpoint) -> Result<()>,
    {
        let _identities = crate::connection::StagingIdentityScope::enter();
        // Bind the run's timing context so sub-phases timed inside staging
        // operations (source materialization, hydration) reach the run timeline.
        let _timing = homeboy_core::observation::store::database_path()
            .map_err(|error| {
                homeboy_core::log_status!("observe", "phase timing persistence failed: {}", error)
            })
            .ok()
            .map(|path| {
                homeboy_core::observation::phase_context::enter(Some((
                    path,
                    request.recipe.run_id.clone(),
                )))
            });
        let token = cancellation.clone();
        let control = workspace_stage_control(
            Some(&request.durable_agent_task_plan),
            Arc::new(move || token.is_cancelled()),
        );
        if checkpoint.final_runner_job_id.is_none() {
            control.checkpoint()?;
        }
        // Handoff accepts contract-compatible builds; durable stage validation
        // checks recorded IDs/digests, not the currently selected runner build.
        // Controller generation pins therefore do not protect this handoff.
        self.operations
            .validate_recorded_identities(request, &checkpoint)?;
        let mut substrate_wait = SubstrateWait::default();
        loop {
            if cancellation.is_cancelled() {
                checkpoint.finish_phase_timing("cancelled");
                persist(&checkpoint)?;
                return Err(Self::cancellation_error());
            }
            if checkpoint.phase == LabStagingPhase::Completed {
                return Ok(checkpoint);
            }
            let prior = checkpoint.clone();
            let recovering = checkpoint.stage_intent.is_some();
            let intent = checkpoint
                .stage_intent
                .clone()
                .unwrap_or_else(|| checkpoint.intent_for_current_action());
            if !recovering {
                checkpoint.stage_intent = Some(intent.clone());
                checkpoint.start_phase_timing();
                checkpoint = LabStagingCheckpoint::validated_transition(&prior, checkpoint)?;
                // Intent must survive a crash before the effect can begin.
                persist(&checkpoint)?;
            } else if checkpoint.phase_started_at.is_none() {
                checkpoint.start_phase_timing();
                persist(&checkpoint)?;
            }
            let recovered = match recovering
                .then(|| {
                    homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                        .time("stage.lab.recover_checkpoint", || {
                            self.operations.recover_stage(request, &checkpoint, &intent)
                        })
                })
                .transpose()
            {
                Ok(recovered) => recovered.flatten(),
                Err(error) => {
                    if substrate_wait.defer(&error, cancellation) {
                        checkpoint.finish_phase_timing("deferred");
                        persist(&checkpoint)?;
                        continue;
                    }
                    return Err(error);
                }
            };
            if recovered.is_none() {
                if let Some(failure) = &checkpoint.workspace_construction_failure {
                    let error = Error::new(
                        homeboy_core::error::ErrorCode::from_str(&failure.code)
                            .unwrap_or(homeboy_core::error::ErrorCode::InternalUnexpected),
                        failure.message.clone(),
                        failure.details.clone(),
                    );
                    return Err(error.with_retryable(false));
                }
            }
            let effect = (|| -> Result<LabStagingStageEffect> {
                Ok(match recovered {
                    Some(effect) => effect,
                    None => match checkpoint.next_action() {
                        LabStagingPhase::AcceptedMaterializeWorkspace => {
                            let handoff_identity =
                                homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                                    .time::<_, homeboy_core::Error>(
                                    "stage.lab.source_materialization.handoff_validation",
                                    || self.operations.validate_handoff_identity(request),
                                )?;
                            let (source_snapshot_id, workspace_id) =
                                self.operations.materialize_workspace(
                                    request,
                                    &checkpoint,
                                    handoff_identity,
                                    cancellation,
                                )?;
                            LabStagingStageEffect::Workspace(source_snapshot_id, workspace_id)
                        }
                        LabStagingPhase::MaterializeRuntime => {
                            LabStagingStageEffect::Runtime(self.operations.materialize_runtime(
                                request,
                                &checkpoint,
                                cancellation,
                            )?)
                        }
                        LabStagingPhase::HydrateDependencies => {
                            LabStagingStageEffect::Hydration(self.operations.hydrate_dependencies(
                                request,
                                &checkpoint,
                                cancellation,
                            )?)
                        }
                        LabStagingPhase::DispatchRunner => LabStagingStageEffect::Dispatch(
                            self.operations
                                .dispatch_runner(request, &checkpoint, cancellation)?,
                        ),
                        LabStagingPhase::ObserveRunner => {
                            let runner_job_id =
                                checkpoint.final_runner_job_id.as_deref().ok_or_else(|| {
                                    Error::internal_unexpected(
                                        "Lab staging observation has no final runner job identity",
                                    )
                                })?;
                            self.observe_runner_within_budget(
                                request,
                                &checkpoint,
                                runner_job_id,
                                cancellation,
                                staging_poll_budget(request),
                            )?;
                            LabStagingStageEffect::Observe
                        }
                        LabStagingPhase::Completed => {
                            unreachable!("completed staging has no effect")
                        }
                    },
                })
            })();
            let effect = match effect {
                Ok(effect) => effect,
                Err(error) => {
                    // A busy, promoting or momentarily unreachable runner is a
                    // wait (#17765). The stage intent stays recorded, so the
                    // next pass reconciles this phase through `recover_stage`.
                    if substrate_wait.defer(&error, cancellation) {
                        checkpoint.finish_phase_timing("deferred");
                        persist(&checkpoint)?;
                        continue;
                    }
                    if checkpoint.phase == LabStagingPhase::AcceptedMaterializeWorkspace {
                        checkpoint.workspace_construction_failure =
                            Some(LabWorkspaceConstructionFailure {
                                code: error.code.as_str().to_string(),
                                message: error.message.clone(),
                                details: error.details.clone(),
                            });
                    }
                    checkpoint.finish_phase_timing(if cancellation.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    });
                    persist(&checkpoint)?;
                    return Err(error);
                }
            };
            // Workspace completion has a durable attachment, and dispatch has
            // an accepted child binding: checkpoint those known effects before
            // observing cancellation. Other stages retain their existing
            // partial-effect reconciliation boundary.
            if cancellation.is_cancelled()
                && !matches!(
                    effect,
                    LabStagingStageEffect::Workspace(_, _) | LabStagingStageEffect::Dispatch(_)
                )
            {
                checkpoint.finish_phase_timing("cancelled");
                persist(&checkpoint)?;
                return Err(Self::cancellation_error());
            }
            substrate_wait = SubstrateWait::default();
            checkpoint.finish_phase_timing("succeeded");
            checkpoint = match effect {
                LabStagingStageEffect::Workspace(source_snapshot_id, workspace_id) => {
                    LabStagingCheckpoint {
                        phase: LabStagingPhase::MaterializeRuntime,
                        source_snapshot_id: Some(source_snapshot_id),
                        workspace_id: Some(workspace_id),
                        workspace_construction_failure: None,
                        stage_intent: None,
                        ..checkpoint
                    }
                }
                LabStagingStageEffect::Runtime(runtime_id) => LabStagingCheckpoint {
                    phase: LabStagingPhase::HydrateDependencies,
                    runtime_id: Some(runtime_id),
                    stage_intent: None,
                    ..checkpoint
                },
                LabStagingStageEffect::Hydration(hydration_id) => LabStagingCheckpoint {
                    phase: LabStagingPhase::DispatchRunner,
                    hydration_id: Some(hydration_id),
                    stage_intent: None,
                    ..checkpoint
                },
                LabStagingStageEffect::Dispatch(runner_job_id) => LabStagingCheckpoint {
                    phase: LabStagingPhase::ObserveRunner,
                    final_runner_job_id: Some(runner_job_id),
                    stage_intent: None,
                    ..checkpoint
                },
                LabStagingStageEffect::Observe => LabStagingCheckpoint {
                    phase: LabStagingPhase::Completed,
                    stage_intent: None,
                    ..checkpoint
                },
            };
            checkpoint = LabStagingCheckpoint::validated_transition(&prior, checkpoint)?;
            // Persist before beginning another effect, so recovery cannot repeat
            // an already admitted remote operation.
            homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                .time("stage.lab.persist_checkpoint", || persist(&checkpoint))?;
        }
    }
}

impl LabStagingExecutionAdapter for StageExecutionAdapter {
    fn resume(
        &self,
        request: &LabStagingExecutionRequest,
        mut checkpoint: LabStagingCheckpoint,
        cancellation: LabStagingCancellationToken,
        job: ControllerJobHandle,
    ) -> Result<LabStagingCheckpoint> {
        if checkpoint.final_runner_job_id.is_none() {
            match self.operations.recover_admitted_runner_job(request)? {
                Some(job_id) => {
                    checkpoint.final_runner_job_id = Some(job_id);
                    checkpoint.phase = LabStagingPhase::ObserveRunner;
                    checkpoint.stage_intent = None;
                }
                None if checkpoint.phase == LabStagingPhase::DispatchRunner
                    && checkpoint.stage_intent.is_some() =>
                {
                    // An admission intent may have escaped before its receipt.
                    // Only proven absence permits another dispatch; cancelling
                    // a discovered job must not create a replacement admission.
                    let absent = self
                        .settle_cancellation(request, &checkpoint)
                        .map_err(|error| error.with_retryable(true))?;
                    if !absent {
                        return Err(Error::internal_unexpected(
                            "Lab staging dispatch has no runner job after daemon restart; retry the Cook",
                        ).with_retryable(true));
                    }
                    let mut settled = checkpoint.clone();
                    settled.stage_intent = None;
                    checkpoint = LabStagingCheckpoint::validated_transition(&checkpoint, settled)?;
                }
                None => {}
            }
        }
        self.execute(request, checkpoint, cancellation, job)
    }

    fn execute(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: LabStagingCheckpoint,
        cancellation: LabStagingCancellationToken,
        job: ControllerJobHandle,
    ) -> Result<LabStagingCheckpoint> {
        self.execute_with_checkpoint(request, checkpoint, &cancellation, |checkpoint| {
            job.checkpoint(serde_json::to_value(checkpoint).map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("serialize Lab staging checkpoint".to_string()),
                )
            })?)?;
            record_checkpointed_lifecycle_phase(request, checkpoint)
        })
    }

    fn cancel(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<()> {
        self.settle_cancellation(request, checkpoint).map(|_| ())
    }
}

impl StageExecutionAdapter {
    /// Returns true only when no runner admission was found and absence is proven.
    fn settle_cancellation(
        &self,
        request: &LabStagingExecutionRequest,
        checkpoint: &LabStagingCheckpoint,
    ) -> Result<bool> {
        self.operations
            .validate_recorded_identities(request, checkpoint)?;
        let runner_job_id = match checkpoint.final_runner_job_id.clone() {
            Some(job_id) => Some(job_id),
            None => self.operations.recover_admitted_runner_job(request)?,
        };
        match runner_job_id {
            Some(job_id) => match self
                .operations
                .cancel_and_reconcile_runner_job(request, &job_id)
            {
                Err(error)
                    if error.details.get("http_status").and_then(Value::as_u64) == Some(404) =>
                {
                    Ok(false)
                }
                result => result.map(|_| false),
            },
            None => {
                if self.operations.cancel_active_staging_jobs(request)? > 0 {
                    Ok(false)
                } else {
                    self.operations.prove_no_runner_admission(request)?;
                    Ok(true)
                }
            }
        }
    }
}

homeboy_engine_primitives::provider_registry_arc! {
    provider: dyn LabStagingExecutionAdapter,
    /// Install an execution adapter after its owner has registered the driver.
    register: pub(crate) fn install_production_execution_adapter,
    /// The installed production execution adapter, if any. There is no no-op
    /// adapter: an absent adapter means routing is not ready, which every
    /// caller below reports in its own shape.
    optional: fn installed_production_adapter,
}

pub(crate) fn require_production_adapter() -> Result<Arc<dyn LabStagingExecutionAdapter>> {
    installed_production_adapter().ok_or_else(|| {
        Error::internal_unexpected(
            "Lab staging controller is registered but its production execution adapter is unavailable",
        )
    })
}

/// Registration makes the durable driver available to its owner. Traffic stays
/// disabled until every subsequent stage has a production implementation.
pub(crate) fn routing_ready() -> bool {
    installed_production_adapter().is_some()
}

/// Enable the production staging implementation after generic driver
/// registration. Keeping this explicit prevents partial embedders from routing
/// detached work before they initialize the Lab runtime.
/// Enabling is idempotent and keyed on the installed adapter itself, so
/// routing is ready exactly when an adapter is installed.
pub fn enable_production_routing() {
    let mut slot = provider_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        *slot = Some(Arc::new(StageExecutionAdapter::new(Arc::new(
            ProductionLabStagingOperations,
        ))));
    }
}

fn cancellations() -> &'static Mutex<HashMap<String, LabStagingCancellationToken>> {
    static CANCELLATIONS: OnceLock<Mutex<HashMap<String, LabStagingCancellationToken>>> =
        OnceLock::new();
    CANCELLATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct CancellationGuard(String);

impl Drop for CancellationGuard {
    fn drop(&mut self) {
        cancellations()
            .lock()
            .expect("Lab staging cancellation lock")
            .remove(&self.0);
    }
}

pub struct LabStagingDispatchDriver;

/// No staging work may begin for an attempt that already terminalized. Its
/// controller lifecycle is closed, so the dispatch job must terminalize with
/// it instead of admitting new work that could escape the controller.
fn ensure_linked_attempt_not_terminal(run_id: &str) -> Result<()> {
    let Ok(record) = homeboy_agents::agent_task_lifecycle::reconcile_status(run_id) else {
        // The durable recipe and plan attachments remain the staging
        // authority; a missing run record is handled by their validation.
        return Ok(());
    };
    if record.state().is_terminal() {
        return Err(Error::validation_invalid_argument(
            "run_id",
            format!(
                "Lab staging dispatch cannot start for agent-task run `{}` that already terminalized as {:?}",
                run_id, record.state()
            ),
            Some(run_id.to_string()),
            Some(vec![
                "The linked agent-task attempt is terminal; its staging dispatch job is reconciled from that terminal state.".to_string(),
            ]),
        ));
    }
    Ok(())
}

impl LabStagingDispatchDriver {
    fn envelope(value: &Value) -> Result<LabStagingDispatchEnvelope> {
        let envelope: LabStagingDispatchEnvelope =
            serde_json::from_value(value.clone()).map_err(|error| {
                Error::validation_invalid_argument(
                    "request",
                    format!("invalid Lab staging dispatch envelope: {error}"),
                    None,
                    None,
                )
            })?;
        envelope.validate()?;
        Ok(envelope)
    }

    fn checkpoint(value: Value) -> Result<LabStagingCheckpoint> {
        let checkpoint: LabStagingCheckpoint = serde_json::from_value(value).map_err(|error| {
            Error::validation_invalid_argument(
                "checkpoint",
                format!("invalid Lab staging checkpoint: {error}"),
                None,
                None,
            )
        })?;
        checkpoint.validate()?;
        Ok(checkpoint)
    }

    fn execute_checkpoint(
        &self,
        checkpoint: LabStagingCheckpoint,
        job: ControllerJobHandle,
        resume: bool,
    ) -> Result<Value> {
        // One store: the staging-controller failure and the pre-execution failure
        // beside it describe one checkpoint (#7505).
        let lab_lifecycle_store =
            homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
        checkpoint.validate()?;
        // A terminalized linked attempt closes the staging lifecycle before any
        // pre-dispatch work can begin. Once a runner job was admitted the
        // checkpoint's runner identity is the durable child evidence, and the
        // linked run's terminal state reconciles this job instead.
        if matches!(
            checkpoint.phase,
            LabStagingPhase::AcceptedMaterializeWorkspace
                | LabStagingPhase::MaterializeRuntime
                | LabStagingPhase::HydrateDependencies
        ) {
            ensure_linked_attempt_not_terminal(&checkpoint.run_id)?;
        }
        let adapter = require_production_adapter()?;
        let request = match &checkpoint.input {
            LabStagingInputRef::AgentTaskAttempt { recipe, .. } => {
                load_validated_staging_request(&checkpoint.run_id, &checkpoint.runner_id, recipe)?
            }
        };
        let expected_identity = checkpoint.clone();
        let run_id = checkpoint.run_id.clone();
        let token = cancellations()
            .lock()
            .expect("Lab staging cancellation lock")
            .entry(run_id.clone())
            .or_default()
            .clone();
        let _cleanup = CancellationGuard(run_id);
        let result = if resume {
            adapter.resume(&request, checkpoint, token, job.clone())
        } else {
            adapter.execute(&request, checkpoint, token, job.clone())
        };
        let checkpoint = result.inspect_err(|error| {
            if !job.is_cancelled()
                && homeboy_agents::agent_task_lifecycle::record_pre_execution_failure_in_store(&lab_lifecycle_store, &request.recipe.run_id,
                    &request.durable_agent_task_plan,
                    error.details["pre_execution_phase"].as_str().unwrap_or("lab_staging_controller"),
                    error,
                )
                .is_ok()
            {
                let _ = homeboy_agents::agent_task_lifecycle::record_lab_staging_controller_failure_in_store(&lab_lifecycle_store, &request.recipe.run_id,
                    &format!("{:?}", expected_identity.phase),
                    &job.job_id(),
                );
            }
        })?;
        checkpoint.validate()?;
        let checkpoint =
            LabStagingCheckpoint::validated_transition(&expected_identity, checkpoint)?;
        job.checkpoint(serde_json::to_value(&checkpoint).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize Lab staging checkpoint".to_string()),
            )
        })?)?;
        serde_json::to_value(checkpoint).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize Lab staging result".to_string()),
            )
        })
    }
}

impl ControllerJobDriver for LabStagingDispatchDriver {
    fn job_type(&self) -> &'static str {
        LAB_STAGING_DISPATCH_JOB_TYPE
    }
    fn version(&self) -> u32 {
        LAB_STAGING_DISPATCH_VERSION
    }
    fn public_request(&self, request: &Value) -> Result<Value> {
        Ok(Self::envelope(request)?.public_projection())
    }
    fn public_progress(&self, progress: &Value) -> Result<Value> {
        let checkpoint = Self::checkpoint(progress.clone())?;
        Ok(checkpoint.public_projection())
    }
    fn public_result(&self, result: &Value) -> Result<Value> {
        let checkpoint = Self::checkpoint(result.clone())?;
        Ok(checkpoint.public_projection())
    }
    fn public_error(&self, error: &Error) -> ControllerJobPublicError {
        ControllerJobPublicError {
            message: error.message.clone(),
            data: json!({
                "classification": "lab_staging",
                "code": error.code.as_str(),
                "details": error.details,
            }),
        }
    }
    fn validate_secret_references(&self, request: &Value) -> Result<()> {
        Self::envelope(request).map(|_| ())
    }
    fn linked_durable_run_id(&self, request: &Value) -> Option<String> {
        Self::envelope(request).ok().map(|envelope| envelope.run_id)
    }
    fn execution_owner(
        &self,
        request: &Value,
        checkpoint: Option<&Value>,
    ) -> Result<Option<controller_job_driver::ControllerJobExecutionOwner>> {
        Self::envelope(request)?;
        if let Some(checkpoint) = checkpoint {
            Self::checkpoint(checkpoint.clone())?;
        }
        // This driver owns a controller-local observer, not the runner's
        // executor. Runner admission and cancellation remain fenced by the
        // durable run identity in the staging adapter. Reclaiming the observer
        // must therefore remain safe across any number of daemon restarts.
        Ok(Some(
            controller_job_driver::ControllerJobExecutionOwner::None,
        ))
    }
    fn recovery_checkpoint(&self, request: &Value) -> Result<Option<Value>> {
        // Reconstruct identity only: recovery must never call prepare or launch
        // a fresh staging pipeline when no checkpoint survived admission.
        let envelope = Self::envelope(request)?;
        serde_json::to_value(LabStagingCheckpoint::initial(&envelope))
            .map(Some)
            .map_err(|error| Error::internal_json(error.to_string(), None))
    }
    fn prepare(&self, request: Value) -> Result<Value> {
        let envelope = Self::envelope(&request)?;
        // Cancellation ownership is durable before prepare can race with a
        // caller cancelling a queued controller job.
        cancellations()
            .lock()
            .expect("Lab staging cancellation lock")
            .entry(envelope.run_id.clone())
            .or_default();
        // A cancelled or otherwise terminal attempt must not admit staging
        // work: its lifecycle is closed, so this job terminalizes with it.
        ensure_linked_attempt_not_terminal(&envelope.run_id)?;
        // Resolve only durable, owner-controlled input before the daemon can
        // accept the job. Stage execution remains intentionally uninstalled.
        let recipe = match &envelope.input {
            LabStagingInputRef::AgentTaskAttempt { recipe, .. } => recipe,
        };
        if let Err(error) =
            load_validated_staging_request(&envelope.run_id, &envelope.runner_id, recipe)
        {
            // Prepare runs before any Lab side effect. Project malformed recipe,
            // durable-plan, and readiness failures onto the parent attempt so
            // callers receive terminal retry guidance rather than a stranded
            // controller job with an otherwise queued parent.
            if let Ok(plan) =
                homeboy_agents::agent_task_lifecycle::load_controller_plan(&envelope.run_id)
            {
                let _ = homeboy_agents::agent_task_lifecycle::record_pre_execution_failure(
                    &envelope.run_id,
                    &plan,
                    "lab_staging_prepare",
                    &error,
                );
            }
            return Err(error);
        }
        serde_json::to_value(LabStagingCheckpoint::initial(&envelope)).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize Lab staging checkpoint".to_string()),
            )
        })
    }
    fn execute(&self, prepared: Value, job: ControllerJobHandle) -> Result<Value> {
        self.execute_checkpoint(Self::checkpoint(prepared)?, job, false)
    }
    fn resume(&self, checkpoint: Value, job: ControllerJobHandle) -> Result<Value> {
        self.execute_checkpoint(Self::checkpoint(checkpoint)?, job, true)
    }
    fn cancel(&self, prepared: &Value) -> Result<()> {
        let checkpoint = Self::checkpoint(prepared.clone())?;
        let request = match &checkpoint.input {
            LabStagingInputRef::AgentTaskAttempt { recipe, .. } => {
                load_validated_staging_request(&checkpoint.run_id, &checkpoint.runner_id, recipe)?
            }
        };
        let token = cancellations()
            .lock()
            .expect("Lab staging cancellation lock")
            .entry(checkpoint.run_id.clone())
            .or_default()
            .clone();
        let adapter = require_production_adapter()?;
        token.cancel();
        adapter.cancel(&request, &checkpoint)
    }
}

/// Registers the Lab driver once for daemon and CLI processes.
pub fn register() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    // Driver registration is intentionally independent of traffic enablement.
    // The production adapter stays uninstalled until the offload gate is
    // explicitly approved in a later change.
    REGISTERED.get_or_init(|| {
        controller_job_driver::register_controller_job_driver(Arc::new(LabStagingDispatchDriver))
            .expect("register Lab staging controller driver");
    });
}

#[cfg(test)]
mod stale_lease_rejection_tests {
    use super::*;

    #[test]
    fn only_stale_lease_rejections_are_retryable() {
        let stale = serde_json::json!({
            "success": false,
            "data": {"details": {}, "error": "internal.unexpected", "hints": [], "message": "daemon lease is not fresh"},
            "error": {"details": {}, "error": "internal.unexpected", "hints": [], "message": "daemon lease is not fresh"}
        });
        let error = controller_job_from_response(&stale, 500).expect_err("rejected");
        assert_eq!(error.retryable, Some(true));

        let invalid =
            serde_json::json!({"success": false, "error": {"message": "invalid request"}});
        let error = controller_job_from_response(&invalid, 400).expect_err("rejected");
        assert_ne!(error.retryable, Some(true));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_with_task_metadata(
        metadata: serde_json::Value,
    ) -> homeboy_agents::agent_task_scheduler::AgentTaskPlan {
        homeboy_agents::agent_task_scheduler::AgentTaskPlan::new(
            "deferred-plan",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "provider",
                "executor": { "backend": "fixture" },
                "instructions": "deferred staging",
                "workspace": { "root": "/tmp/source" },
                "metadata": metadata,
            }))
            .expect("task")],
        )
    }

    /// Workspace control checks cancellation on every 25 ms child poll; the
    /// durable source behind it is read at most once per interval, and a
    /// cancellation, once seen, stays observed.
    #[test]
    fn throttled_cancellation_reads_the_source_once_per_interval() {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let check = throttled_cancellation(
            {
                let reads = reads.clone();
                let cancelled = cancelled.clone();
                Arc::new(move || {
                    reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    cancelled.load(std::sync::atomic::Ordering::SeqCst)
                })
            },
            Duration::from_millis(50),
        );
        for _ in 0..100 {
            assert!(!check());
        }
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        assert!(check());
        cancelled.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(check());
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A sealed source artifact excludes `.git` and is extracted on the runner
    /// without rebinding the Cook admission identity, so a Cook attempt staged
    /// that way always failed `committed_harvest_preflight` with "source
    /// workspace no longer matches its Cook admission identity attestation".
    /// Only repositories small enough to fit the sealed bounds took that path,
    /// which is why the failure looked repository-specific (#15831).
    #[test]
    fn deferred_cook_plans_require_the_git_workspace_stage() {
        assert!(deferred_plan_requires_cook_workspace_stage(
            &plan_with_task_metadata(serde_json::json!({
                "cook_workspace_identity": { "canonical_path": "/tmp/source" }
            }))
        ));
        assert!(!deferred_plan_requires_cook_workspace_stage(
            &plan_with_task_metadata(serde_json::json!({ "cook_workspace_identity": null }))
        ));
        assert!(!deferred_plan_requires_cook_workspace_stage(
            &plan_with_task_metadata(serde_json::json!({}))
        ));
    }
    use homeboy_core::api_jobs::JobEventKind;
    use homeboy_core::lab_contract::LabCommandContract;
    use homeboy_core::test_support::ControllerJobHarness;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Drop whatever adapter a previous test installed. The registry is a
    /// process global, so tests that assert the "no adapter installed" branch
    /// have to clear it explicitly.
    fn clear_installed_adapter() {
        *provider_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn recipe_command() -> LabOffloadCommand {
        LabOffloadCommand {
            required_extensions: vec!["agent-runtime".to_string()],
            required_capabilities: vec![homeboy_core::lab_contract::LabRunnerWorkloadCapability {
                name: "agent-task".to_string(),
                required: true,
            }],
            workload: None,
            ..homeboy_core::lab_routing::lab_offload_command_from_contract(
                LabCommandContract::portable("agent-task run-plan", None, false, &[]),
                Vec::new(),
            )
        }
    }

    fn recipe_request<'a>(
        command: Option<LabOffloadCommand>,
        args: &'a [String],
        env: HashMap<String, String>,
    ) -> LabOffloadRequest<'a> {
        LabOffloadRequest {
            // Staging tests exercise durable state independently of controller
            // routing. Use the explicit compatibility decision for that fixture
            // boundary; production callers must provide their routed decision.
            placement_decision: homeboy_core::lab_routing::compatibility_placement_decision(
                homeboy_lab_contract::Placement::Lab,
                Some("lab-1"),
                false,
            ),
            command,
            normalized_args: args,
            placement: homeboy_lab_contract::Placement::Lab,
            detach_after_handoff: true,
            source_path: Some(std::path::Path::new("/work/source")),
            require_controller_git_bundle: true,
            job_overrides: homeboy_core::lab_offload::LabJobOverrides {
                env,
                secret_env_names: vec!["AGENT_TOKEN".to_string()],
                workspace_root: Some("/runner/workspaces".to_string()),
            },
            ..LabOffloadRequest::for_test(args)
        }
    }

    fn submit_recipe_run(run_id: &str) {
        homeboy_agents::agent_task_lifecycle::submit_plan(
            &homeboy_agents::agent_task_scheduler::AgentTaskPlan::new("recipe-plan", Vec::new()),
            Some(run_id),
        )
        .expect("submit durable attempt");
    }

    #[cfg(unix)]
    #[test]
    fn deferred_source_cancellation_reaps_a_blocked_git_index_and_fences_handoff() {
        crate::test_support::with_isolated_home(|home| {
            let run_id = "blocked-source-index";
            submit_recipe_run(run_id);
            let store =
                homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .expect("store");
            let mut plan =
                homeboy_agents::agent_task_scheduler::AgentTaskPlan::new("source-plan", Vec::new());
            plan.options.execution_budget.deadline_unix_ms = Some(now_unix_ms() + 5_000);
            let source = home.path().join("source");
            let bin = home.path().join("bin");
            let started = home.path().join("git-started");
            std::fs::create_dir_all(&source).expect("source directory");
            std::fs::create_dir_all(&bin).expect("bin directory");
            std::fs::write(source.join("input.txt"), "source input").expect("source file");
            let git = bin.join("git");
            homeboy_test_support::write_executable(&git, format!(
                    "#!/bin/sh\npid_file={}\nprintf '%s' \"$$\" > \"$pid_file.tmp\"\n/bin/mv \"$pid_file.tmp\" \"$pid_file\"\nexec /bin/sleep 30\n",
                    homeboy_core::error::posix_quote_arg(&started.to_string_lossy())
                ), 0o755)
            .expect("blocked Git fixture");

            let _path = homeboy_core::test_support::EnvVarGuard::set("PATH", &bin);
            let worker_store = store.clone();
            let worker_source = source.clone();
            let worker = std::thread::spawn(move || {
                materialize_deferred_source(
                    &worker_store,
                    run_id,
                    "lab-fixture",
                    &plan,
                    |control| {
                        SourceArtifactTransfer::from_directory_controlled(
                            "source",
                            &worker_source,
                            control,
                        )
                    },
                )
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !started.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(started.exists(), "owned Git process never entered");
            let child_pid: i32 = std::fs::read_to_string(&started)
                .expect("child identity")
                .parse()
                .expect("child PID");
            let mut record = store.read_record(run_id).expect("materializing record");
            assert_eq!(
                record.runner_phase().phase.as_deref(),
                Some("source_materialization")
            );
            assert!(record.runner_job_id().is_none());
            record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Cancelled);
            store.write_record(&record).expect("durable cancellation");
            let error = worker
                .join()
                .expect("source worker")
                .expect_err("cancelled source construction");
            assert_eq!(error.details["workspace_sync"]["cancelled"], true);
            assert_eq!(
                unsafe { libc::kill(child_pid, 0) },
                -1,
                "cancelled materialization child was not reaped"
            );
            assert!(ensure_deferred_source_active(&store, run_id).is_err());
            let observation = homeboy_core::observation::ObservationStore::open_initialized_at(
                store.observation_db_path(),
            )
            .expect("reopen timing store");
            let spans = observation
                .phase_spans(run_id)
                .expect("stored timings")
                .spans;
            let source_span = spans
                .iter()
                .find(|span| span.id == "stage.lab.source_materialization")
                .expect("source timing");
            assert_eq!(
                source_span.status,
                homeboy_engine_primitives::phase_timing::PhaseStatus::Failed
            );
            assert!(source_span.duration_ms.is_some());
            assert!(spans.iter().any(|span| span.id
                == "stage.lab.source_materialization.checkpoint_record_writes"
                && span.duration_ms.is_some()));
            assert_eq!(
                store.read_record(run_id).expect("terminal record").state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            let timeout_run = "source-deadline";
            submit_recipe_run(timeout_run);
            let mut timeout_plan = homeboy_agents::agent_task_scheduler::AgentTaskPlan::new(
                "timeout-plan",
                Vec::new(),
            );
            timeout_plan.options.execution_budget.deadline_unix_ms = Some(now_unix_ms() + 200);
            let failure = materialize_deferred_source(
                &store,
                timeout_run,
                "lab-fixture",
                &timeout_plan,
                |control| {
                    SourceArtifactTransfer::from_directory_controlled("source", &source, control)
                },
            )
            .expect_err("blocked construction must expire");
            assert_eq!(failure.details["workspace_sync"]["timed_out"], true);
            assert_eq!(
                failure.details["lab_source_materialization"]["runner_job_accepted"],
                false
            );
            assert_eq!(
                store
                    .read_record(timeout_run)
                    .expect("failed source record")
                    .state(),
                homeboy_lifecycle_contract::RunExecutionState::Failed
            );
        });
    }

    #[test]
    fn detached_staging_publishes_planned_ownership_before_daemon_convergence() {
        crate::test_support::with_isolated_home(|_| {
            clear_installed_adapter();
            register();
            enable_production_routing();

            let run_id = "detached-staging-daemon-convergence";
            let plan = homeboy_agents::agent_task_scheduler::AgentTaskPlan::new(
                "detached-staging-daemon-convergence",
                Vec::new(),
            );
            submit_recipe_run(run_id);
            let args = vec!["agent-task".to_string(), "run-plan".to_string()];
            let mut request = recipe_request(Some(recipe_command()), &args, HashMap::new());
            request.durable_agent_task_plan = Some(&plan);

            let result = submit_detached_staging_with_daemon_ensure(
                run_id,
                "lab-1",
                crate::RunnerTunnelMode::DirectSsh,
                &request,
                || {
                    let report =
                        homeboy_agents::agent_task_service::reconcile_stale_active_runs(false)
                            .expect("reconcile during daemon convergence");
                    assert_eq!(report.reconciled, 0, "{report:#?}");

                    let record = homeboy_agents::agent_task_lifecycle::exact_record(run_id)
                        .expect("planned Lab proxy");
                    assert!(!record.state().is_terminal(), "{record:#?}");
                    assert_eq!(record.runner_execution_status(), Some("planned"));
                    assert_eq!(
                        record.runner_phase().phase.as_deref(),
                        Some("materializing")
                    );
                    Err(Error::internal_unexpected("stop after ownership assertion"))
                },
                crate::resolve_runner_staging_transport,
            );
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("fixture must stop before controller daemon submission"),
            };

            assert_ne!(error.message, "missing_runner_pid");
        });
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_tracked_symlink_is_not_eligible_for_scalable_source_fallback() {
        let source = tempfile::tempdir().expect("source");
        assert!(homeboy_test_support::git::GitFixture::new(source.path())
            .try_execute(&["init"])
            .map(|output| output.status)
            .expect("init")
            .success());
        std::os::unix::fs::symlink("/etc/passwd", source.path().join("escape"))
            .expect("create escape link");
        assert!(homeboy_test_support::git::GitFixture::new(source.path())
            .try_execute(&["add", "escape"])
            .map(|output| output.status)
            .expect("track link")
            .success());
        let error = SourceArtifactTransfer::from_directory("unsafe-link", source.path())
            .expect_err("unsafe link remains terminal");
        assert!(!source_artifact_exceeds_transfer_bounds(&error));
    }

    fn with_deferred_staging_runner(test: impl FnOnce(&Path, &crate::RunnerSession, &Path)) {
        use crate::runner_staging_store::ProductionStagingProvider;
        use homeboy_core::daemon::runner_staging::RunnerStagingProvider;
        use homeboy_core::provider_input::{self, Input, Relay};

        crate::test_support::with_isolated_home(|home| {
            register();
            enable_production_routing();
            let runner_root = home.path().join("runner-data");
            std::fs::create_dir(&runner_root).expect("runner data directory");
            let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
                runner_root.join("jobs.json"),
            )
            .expect("runner jobs");
            let listener = TcpListener::bind("127.0.0.1:0").expect("runner listener");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let endpoint = format!("http://{}", listener.local_addr().expect("runner address"));
            let mut session = convergence_status("fixture")
                .session
                .expect("session fixture");
            session.runner_id = "lab-1".into();
            session.local_url = Some(endpoint);
            let runner_id = session.runner_id.clone();
            let mailbox_root = runner_root.clone();
            let (shutdown, stopped) = std::sync::mpsc::channel::<()>();
            let server = std::thread::spawn(move || loop {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if !matches!(
                            stopped.recv_timeout(Duration::from_millis(5)),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                        ) {
                            break;
                        }
                        continue;
                    }
                    Err(error) => panic!("runner accept failed: {error}"),
                };
                let request = read_http_request(&mut stream);
                let (headers, body) = request.split_once("\r\n\r\n").expect("HTTP body");
                let path = headers.split_whitespace().nth(1).expect("request path");
                let body = match path {
                    "/runner/staging/capabilities" => json!({
                        "capabilities": ProductionStagingProvider.capabilities(&runner_id).expect("capabilities")
                    }),
                    // Admit the real staged job, but leave it queued so the test
                    // can inspect the environment without starting a provider.
                    "/runner/staging/direct" => ProductionStagingProvider
                        .stage(serde_json::from_str(body).expect("staging request"), &jobs)
                        .expect("admit staged job"),
                    provider_input::STEER_PATH => {
                        let relay: Relay =
                            serde_json::from_str(body).expect("provider input request");
                        provider_input::transaction(
                            &mailbox_root,
                            &relay.mailbox.to_string(),
                            |mailbox| match relay.input {
                                Input::Seed(messages) => {
                                    mailbox.seed(messages);
                                    Ok(Value::Null)
                                }
                                Input::Steer(message) => Ok(json!(mailbox.submit(message))),
                            },
                        )
                        .expect("receive runner input")
                    }
                    _ => panic!("unexpected runner request: {path}"),
                };
                let body = json!({"success": true, "data": {"body": body}}).to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    .expect("runner response");
            });

            let source = home.path().join("source");
            std::fs::create_dir(&source).expect("source directory");
            std::fs::write(source.join("input.txt"), "source input").expect("source file");
            test(&source, &session, &runner_root);
            drop(shutdown);
            server.join().expect("runner endpoint");
        });
    }

    fn submit_refused_daemon_attempt(
        run_id: &str,
        plan: &homeboy_agents::agent_task_scheduler::AgentTaskPlan,
        source: &std::path::Path,
        session: &crate::RunnerSession,
        refusal: &str,
    ) -> crate::controller_fallback_projection::DeferredControllerReceipt {
        let args = ["agent-task".to_string(), "run-plan".to_string()];
        let mut request = recipe_request(Some(recipe_command()), &args, HashMap::new());
        request.source_path = Some(source);
        request.durable_agent_task_plan = Some(plan);
        match submit_detached_staging_with_daemon_ensure(
            run_id,
            &session.runner_id,
            session.mode.clone(),
            &request,
            || Err(Error::internal_unexpected(refusal)),
            |_| {
                crate::runner_staging_store::ProductionRunnerStagingTransport::for_session(
                    session.clone(),
                    None,
                )
            },
        )
        .expect("deferred staging should succeed")
        {
            DetachedStagingSubmission::Deferred(receipt) => *receipt,
            DetachedStagingSubmission::Controller { .. } => panic!("expected deferred staging"),
        }
    }

    #[test]
    fn deferred_staging_delivers_steers_to_the_runner() {
        use homeboy_agents::{agent_task_lifecycle as lifecycle, agent_task_service as service};
        use homeboy_core::provider_input;

        with_deferred_staging_runner(|source, session, runner_root| {
            let cook_id = "deferred-steer-cook";
            let run_id = "deferred-steer-attempt";
            let plan = plan_with_task_metadata(json!({}));
            service::persist_initial_recipe(&service::CookRequest {
                identity: service::CookIdentity {
                    cook_id: cook_id.into(), initial_run_id: run_id.into(), initial_plan: plan.clone(),
                },
                workspace: service::CookWorkspace {
                    to_worktree: "fixture@recipe-only".into(), source_worktree_path: None,
                    task_base_sha: Some("a".repeat(40)), source_refs: Vec::new(),
                },
                provider_transport: service::CookProviderTransport {
                    provider_invocation: None, attempt_dispatcher: None,
                },
                gates: Default::default(),
                retry_policy: service::CookRetryPolicy { max_attempts: 1 },
                finalization: service::CookFinalization {
                    no_finalize: true, draft_pr: false, publish_incomplete_draft: false,
                    publish_mode: Default::default(), base: "main".into(), head: None,
                    title: "Deferred steer fixture".into(), commit_message: "Deferred steer fixture".into(),
                    protected_branches: Vec::new(),
                },
                harvest_context: homeboy_agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                    .expect("harvest context"),
            }).expect("Cook recipe");
            lifecycle::submit_plan(&plan, Some(run_id)).expect("attempt");
            let store =
                lifecycle::AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
            lifecycle::record_cook_attempt_in_store(&store, cook_id, 1, run_id)
                .expect("Cook attempt");

            let steer = |text: &str| {
                let record = service::steer_cook(
                    cook_id,
                    "operator".into(),
                    text.into(),
                    |runner, relay| {
                        assert_eq!(runner, session.runner_id);
                        let response =
                            crate::execution::daemon_api_post_json_for_session_with_broker_token(
                                session,
                                provider_input::STEER_PATH,
                                &json!(relay),
                                None,
                            )?;
                        Ok(
                            crate::execution::canonical_daemon_body(&response, "provider input")?
                                .clone(),
                        )
                    },
                )
                .expect("steer");
                assert_eq!(record["delivery_mode"], "amended_prompt");
            };
            steer("before staging");
            let receipt =
                submit_refused_daemon_attempt(run_id, &plan, source, session, "controller is busy");
            steer("after staging");

            let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
                runner_root.join("jobs.json"),
            )
            .expect("reopen runner jobs");
            let job = jobs
                .staged_direct_execution_envelope(
                    receipt
                        .runner_receipt
                        .handoff
                        .runner_job_id
                        .parse()
                        .expect("job id"),
                    &session.runner_id,
                )
                .expect("read staged execution")
                .expect("staged job");
            let env = job.dispatch.expect("job dispatch").env;
            let token = env
                .get(provider_input::MAILBOX_ENV)
                .expect("job mailbox token");
            let messages = provider_input::transaction(runner_root, token, |mailbox| {
                Ok(mailbox
                    .amendments
                    .iter()
                    .map(|message| message.text.clone())
                    .collect::<Vec<_>>())
            })
            .expect("runner mailbox");
            assert_eq!(messages, ["before staging", "after staging"]);
        });
    }

    #[test]
    fn deferred_staging_records_why_the_controller_daemon_was_refused() {
        with_deferred_staging_runner(|source, session, _| {
            let run_id = "deferred-daemon-refusal";
            let plan = plan_with_task_metadata(json!({}));
            homeboy_agents::agent_task_lifecycle::submit_plan(&plan, Some(run_id))
                .expect("attempt");
            let refusal = "controller is still serving jobs from the previous build";
            let receipt = submit_refused_daemon_attempt(run_id, &plan, source, session, refusal);
            let attachment = homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
                Value,
            >(run_id, DEFERRED_RUNNER_STAGING_RECEIPT_ATTACHMENT_KIND)
            .expect("deferred staging receipt attachment");
            assert_eq!(
                attachment.payload["handoff"]["runner_job_id"],
                receipt.runner_receipt.handoff.runner_job_id
            );
            assert_eq!(
                attachment.payload["controller_daemon_fallback"]["daemon_error"],
                refusal
            );
        });
    }

    fn envelope() -> LabStagingDispatchEnvelope {
        LabStagingDispatchEnvelope::new(
            "attempt-1",
            "lab-1",
            LabStagingInputRef::AgentTaskAttempt {
                run_id: "attempt-1".to_string(),
                recipe: recipe_ref(),
            },
        )
    }

    fn recipe_ref() -> LabStagingRecipeRef {
        LabStagingRecipeRef {
            attachment_digest: "sha256:attachment".to_string(),
            durable_plan_id: "recipe-plan".to_string(),
            canonical_plan_digest: "sha256:plan".to_string(),
        }
    }

    #[test]
    fn staging_idempotency_key_is_stable_per_canonical_request_and_scoped_by_inputs() {
        let envelope = |runner_id: &str| {
            LabStagingDispatchEnvelope::new(
                "retry-attempt",
                runner_id,
                LabStagingInputRef::AgentTaskAttempt {
                    run_id: "retry-attempt".to_string(),
                    recipe: recipe_ref(),
                },
            )
        };

        let first = envelope("lab-a");
        let same = envelope("lab-a");
        let different_scope = envelope("lab-b");
        let first_key = lab_staging_idempotency_key("retry-attempt", &first)
            .expect("canonical staging identity");

        assert_eq!(
            first_key,
            lab_staging_idempotency_key("retry-attempt", &same).expect("same request identity")
        );
        assert_ne!(
            first_key,
            lab_staging_idempotency_key("retry-attempt", &different_scope)
                .expect("distinct scope identity")
        );
        assert!(first_key.is_ascii());
        assert!(first_key.len() <= 128);
        assert!(!first_key.trim().is_empty());

        let wire = serde_json::to_value(&first).expect("serialize dispatch envelope");
        let keys = wire
            .as_object()
            .expect("envelope object")
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(keys, ["input", "run_id", "runner_id", "schema"].into());
    }

    #[test]
    fn envelope_and_checkpoint_round_trip_without_private_input_projection() {
        let envelope = envelope();
        let encoded = serde_json::to_value(&envelope).expect("serialize");
        assert_eq!(
            LabStagingDispatchDriver::envelope(&encoded).expect("parse"),
            envelope
        );
        assert!(envelope.public_projection().get("input").is_none());

        // A mid-stage checkpoint is the resume recipe: it decodes unchanged.
        let mut checkpoint = LabStagingCheckpoint::initial(&envelope);
        assert_eq!(
            checkpoint.phase,
            LabStagingPhase::AcceptedMaterializeWorkspace
        );
        checkpoint.phase = LabStagingPhase::MaterializeRuntime;
        checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
        checkpoint.workspace_id = Some("workspace-1".to_string());
        let recovered = LabStagingDispatchDriver::checkpoint(
            serde_json::to_value(&checkpoint).expect("serialize checkpoint"),
        )
        .expect("recover checkpoint");
        assert_eq!(recovered, checkpoint);

        // The completed result projection never carries the private input.
        checkpoint.phase = LabStagingPhase::Completed;
        checkpoint.runtime_id = Some("runtime-1".to_string());
        checkpoint.hydration_id = Some("hydration-1".to_string());
        checkpoint.final_runner_job_id = Some("runner-job-1".to_string());
        let public = LabStagingDispatchDriver
            .public_result(&serde_json::to_value(checkpoint).expect("serialize"))
            .expect("project");
        assert_eq!(public["phase"], "completed");
        assert!(public.get("input").is_none());
    }

    #[test]
    fn materialized_workspace_recipe_dispatches_the_runner_local_command() {
        let args = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "run-plan".to_string(),
            "--plan".to_string(),
            r#"{"tasks":[{"workspace":{"root":"/controller/homeboy@fix-15226"}}]}"#.to_string(),
        ];
        let mut recipe = LabStagingRecipe::from_request(
            "run-15226",
            "lab-1",
            &recipe_request(Some(recipe_command()), &args, HashMap::new()),
        )
        .expect("recipe");
        let remote_command = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "run-plan".to_string(),
            "--plan".to_string(),
            r#"{"tasks":[{"workspace":{"root":"/runner/_lab_workspaces/homeboy-fix-15226"}}]}"#
                .to_string(),
        ];

        bind_recipe_to_materialized_workspace(&mut recipe, &remote_command);

        assert_eq!(recipe.normalized_args, remote_command);
        assert!(!recipe
            .normalized_args
            .iter()
            .any(|arg| arg.contains("/controller/")));
        recipe
            .validate_with_source_requirement(false)
            .expect("rebound recipe stays a valid portable recipe");
    }

    #[test]
    fn generic_bench_recipe_keeps_controller_source_private() {
        let args = vec![
            "homeboy".to_string(),
            "bench".to_string(),
            "--run-id".to_string(),
            "ssi-fixture-37-20260727-runtime-fixed".to_string(),
            "--path".to_string(),
            "/controller/private/static-site-importer".to_string(),
        ];
        let mut command = recipe_command();
        command.hot_label = "bench".to_string();
        let recipe = LabStagingRecipe::from_request(
            "ssi-fixture-37-20260727-runtime-fixed",
            "lab-1",
            &recipe_request(Some(command), &args, HashMap::new()),
        )
        .expect("generic bench recipe is accepted");

        assert_eq!(
            recipe.source_path.as_deref(),
            Some(std::path::Path::new("/work/source"))
        );
        let envelope = LabStagingDispatchEnvelope::new(
            recipe.run_id.clone(),
            recipe.runner_id.clone(),
            LabStagingInputRef::AgentTaskAttempt {
                run_id: recipe.run_id.clone(),
                recipe: recipe_ref(),
            },
        );
        let public = envelope.public_projection();
        assert!(!public.to_string().contains("/controller/private"));
        assert!(!public.to_string().contains("/work/source"));
    }

    fn read_http_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let mut request = Vec::new();
        let mut content_length = None;
        loop {
            let mut chunk = [0_u8; 4096];
            let count = stream.read(&mut chunk).expect("read request");
            if count == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..count]);
            if content_length.is_none() {
                if let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    content_length = Some(
                        headers
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length: ")
                                    .or_else(|| line.strip_prefix("Content-Length: "))
                            })
                            .map(|value| value.parse::<usize>().expect("content length"))
                            .unwrap_or(0),
                    );
                }
            }
            if let (Some(header_end), Some(content_length)) = (
                request.windows(4).position(|part| part == b"\r\n\r\n"),
                content_length,
            ) {
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
        }
        String::from_utf8(request).expect("UTF-8 request")
    }

    fn controller_job(
        id: uuid::Uuid,
        status: homeboy_core::api_jobs::JobStatus,
    ) -> homeboy_core::api_jobs::Job {
        homeboy_core::api_jobs::Job {
            id,
            operation: format!("controller.{LAB_STAGING_DISPATCH_JOB_TYPE}"),
            status,
            created_at_ms: 1,
            updated_at_ms: 1,
            started_at_ms: None,
            finished_at_ms: None,
            event_count: 0,
            source_snapshot: None,
            path_materialization_plan: None,
            stale_reason: None,
            daemon_lease_id: None,
            target_runner_id: None,
            target_project_id: None,
            artifacts: Vec::new(),
            runner_job_projection: None,
        }
    }

    fn envelope_for_run(run_id: &str) -> LabStagingDispatchEnvelope {
        LabStagingDispatchEnvelope::new(
            run_id,
            "lab-1",
            LabStagingInputRef::AgentTaskAttempt {
                run_id: run_id.to_string(),
                recipe: recipe_ref(),
            },
        )
    }

    /// Terminalize one durable attempt record directly, the way a cancellation
    /// landing between controller-job creation and lifecycle-metadata recording
    /// leaves it: terminal with no `lab_staging_controller_job_id` linkage.
    fn terminalize_attempt_record(run_id: &str) {
        let lifecycle =
            homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store");
        let mut record = lifecycle.read_record(run_id).expect("attempt record");
        record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Cancelled);
        lifecycle
            .write_record(&record)
            .expect("terminalize attempt");
    }

    /// #13619: the driver declares its durable-run linkage so the daemon
    /// persists it at admission — before any staging work can escape the
    /// controller lifecycle — and the durable admission keeps it.
    #[test]
    fn staging_dispatch_declares_and_persists_its_linked_durable_run_id() {
        let run_id = format!("run-13619-linkage-{}", uuid::Uuid::new_v4());
        let envelope = envelope_for_run(&run_id);
        let request = serde_json::to_value(&envelope).expect("serialize envelope");

        assert_eq!(
            LabStagingDispatchDriver
                .linked_durable_run_id(&request)
                .as_deref(),
            Some(run_id.as_str())
        );

        let harness = ControllerJobHarness::new(Arc::new(LabStagingDispatchDriver), request)
            .expect("admit through the durable boundary");
        assert_eq!(
            harness
                .linked_durable_run_id()
                .expect("controller state")
                .as_deref(),
            Some(run_id.as_str()),
            "admission persists the driver-declared linkage"
        );
    }

    /// #13619: once the linked attempt is terminal, neither admission nor an
    /// already claimed job may begin pre-dispatch work, so nothing is left
    /// `running` or materialized after its attempt closed.
    #[test]
    fn staging_refuses_pre_dispatch_work_for_a_terminal_attempt() {
        crate::test_support::with_isolated_home(|_| {
            let run_id = format!("run-13619-terminal-{}", uuid::Uuid::new_v4());
            submit_recipe_run(&run_id);
            let envelope = envelope_for_run(&run_id);
            let request = serde_json::to_value(&envelope).expect("serialize envelope");
            let harness =
                ControllerJobHarness::new(Arc::new(LabStagingDispatchDriver), request.clone())
                    .expect("admit and claim");
            terminalize_attempt_record(&run_id);

            for (entry, result) in [
                ("prepare", LabStagingDispatchDriver.prepare(request)),
                (
                    "execute",
                    LabStagingDispatchDriver.execute_checkpoint(
                        LabStagingCheckpoint::initial(&envelope),
                        harness.handle(),
                        false,
                    ),
                ),
            ] {
                let error = result.expect_err(entry);
                assert!(
                    error.message.contains("already terminalized"),
                    "{entry}: {}",
                    error.message
                );
            }
        });
    }

    #[test]
    fn controller_submission_recovers_create_and_start_after_accepted_response_loss() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let job_id = uuid::Uuid::new_v4();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for index in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept request");
                requests.push(read_http_request(&mut stream));
                if index == 0 || index == 2 {
                    continue;
                }
                let status = if index == 1 {
                    homeboy_core::api_jobs::JobStatus::Queued
                } else {
                    homeboy_core::api_jobs::JobStatus::Running
                };
                let body = json!({
                    "success": true,
                    "data": { "body": { "job": controller_job(job_id, status) } },
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .expect("write response");
            }
            requests
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("client");
        let create_body = json!({
            "type": LAB_STAGING_DISPATCH_JOB_TYPE,
            "version": LAB_STAGING_DISPATCH_VERSION,
            "request": envelope(),
            "idempotency_key": "attempt-1",
        });

        let created = post_controller_job_with_retries(
            &client,
            format!("{endpoint}/controller/jobs"),
            Some(create_body),
            "create test controller job",
        )
        .expect("recover create response");
        let started = post_controller_job_with_retries(
            &client,
            format!("{endpoint}/controller/jobs/{job_id}/start"),
            None,
            "start test controller job",
        )
        .expect("recover start response");
        let requests = server.join().expect("server");

        assert_eq!(created.id, job_id);
        assert_eq!(created.status, homeboy_core::api_jobs::JobStatus::Queued);
        assert_eq!(started.id, job_id);
        assert_eq!(started.status, homeboy_core::api_jobs::JobStatus::Running);
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0], requests[1]);
        assert_eq!(requests[2], requests[3]);
        assert!(requests[0].starts_with("POST /controller/jobs HTTP/1.1"));
        assert!(requests[2].starts_with(&format!("POST /controller/jobs/{job_id}/start HTTP/1.1")));
    }

    #[test]
    fn controller_jobs_endpoint_reuses_identical_retry_and_accepts_changed_immutable_scope() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let accepted = std::thread::spawn(move || {
            let mut by_key: HashMap<String, (Value, uuid::Uuid)> = HashMap::new();
            let mut submissions = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept staging submission");
                let raw = read_http_request(&mut stream);
                let body = raw
                    .split_once("\r\n\r\n")
                    .and_then(|(_, body)| serde_json::from_str::<Value>(body).ok())
                    .expect("controller job request JSON");
                let key = body["idempotency_key"]
                    .as_str()
                    .expect("idempotency key")
                    .to_string();
                assert!(key.is_ascii() && !key.is_empty() && key.len() <= 128);
                let request = body["request"].clone();
                let (prior_request, job_id) = by_key
                    .entry(key)
                    .or_insert_with(|| (request.clone(), uuid::Uuid::new_v4()));
                assert_eq!(*prior_request, request, "a key must bind one request");
                submissions.push(body);
                let response = json!({
                    "success": true,
                    "data": { "body": { "job": controller_job(*job_id, homeboy_core::api_jobs::JobStatus::Queued) } },
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(),
                    response
                )
                .expect("write accepted job response");
            }
            submissions
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("client");
        let original = envelope();
        let identical = original.clone();
        let mut changed = original.clone();
        changed.runner_id = "lab-retry-scope".to_string();
        let envelopes = [original, identical, changed];
        let mut jobs = Vec::new();
        for dispatch in envelopes {
            let run_id = dispatch.run_id.clone();
            let key = lab_staging_idempotency_key(&run_id, &dispatch)
                .expect("derive canonical submission key");
            jobs.push(
                post_controller_job_with_retries(
                    &client,
                    format!("{endpoint}/controller/jobs"),
                    Some(json!({
                        "type": LAB_STAGING_DISPATCH_JOB_TYPE,
                        "version": LAB_STAGING_DISPATCH_VERSION,
                        "request": dispatch,
                        "idempotency_key": key,
                    })),
                    "submit retry staging request",
                )
                .expect("controller accepts staging request"),
            );
        }
        let submissions = accepted.join().expect("mock controller");

        assert_eq!(submissions.len(), 3);
        assert_eq!(submissions[0], submissions[1]);
        assert_ne!(
            submissions[0]["idempotency_key"],
            submissions[2]["idempotency_key"]
        );
        assert_eq!(
            jobs[0].id, jobs[1].id,
            "identical retry reuses accepted job"
        );
        assert_ne!(
            jobs[0].id, jobs[2].id,
            "changed immutable scope is accepted separately"
        );
    }

    #[test]
    fn controller_submission_exhaustion_reports_uncertain_retryable_acceptance() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let server = std::thread::spawn(move || {
            for _ in 0..CONTROLLER_SUBMISSION_ATTEMPTS {
                let (mut stream, _) = listener.accept().expect("accept request");
                let _ = read_http_request(&mut stream);
            }
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("client");

        let error = post_controller_job_with_retries(
            &client,
            format!("{endpoint}/controller/jobs"),
            Some(json!({ "idempotency_key": "attempt-1" })),
            "create test controller job",
        )
        .expect_err("all accepted responses are lost");
        server.join().expect("server");

        assert_eq!(error.retryable, Some(true));
        assert!(error.message.contains("may have been accepted"));
        assert!(error.message.contains("same run identity"));
    }

    #[derive(Default)]
    struct RecordedStageOperations {
        calls: Mutex<Vec<&'static str>>,
        identity_probe: Option<(crate::Runner, String)>,
        reject_handoff_identity: Mutex<bool>,
        fail_hydration: Mutex<bool>,
        cancel_during_hydration: Mutex<bool>,
        cancel_during_workspace: AtomicBool,
        cancel_after_workspace: AtomicBool,
        recovered_runner_job_id: Mutex<Option<String>>,
        active_staging_jobs: AtomicUsize,
        fail_absence_proof: AtomicBool,
        /// Retryable observation failures still to emit before succeeding.
        /// `usize::MAX` never decrements, modelling a permanent failure.
        retryable_observation_failures: AtomicUsize,
        /// Emit a non-retryable observation failure instead of a retryable one.
        non_retryable_observation: AtomicBool,
        observation_calls: AtomicUsize,
        /// Cancel on this observation (1-based). Zero never cancels.
        cancel_after_observations: AtomicUsize,
    }

    impl RecordedStageOperations {
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().expect("calls lock").clone()
        }

        fn record(&self, name: &'static str) {
            self.calls.lock().expect("calls lock").push(name);
            if let Some((runner, path)) = &self.identity_probe {
                assert!(
                    crate::configured_runner_homeboy_build_identity(runner, path)
                        .unwrap()
                        .is_some()
                );
                assert!(
                    crate::connection::configured_runner_homeboy_handshake_evidence(runner, path)
                        .unwrap()
                        .is_some()
                );
            }
        }

        fn fail_hydration_once(&self) {
            *self.fail_hydration.lock().expect("failure lock") = true;
        }

        fn reject_handoff_identity_once(&self) {
            *self
                .reject_handoff_identity
                .lock()
                .expect("handoff identity lock") = true;
        }

        fn cancel_during_hydration_once(&self) {
            *self
                .cancel_during_hydration
                .lock()
                .expect("cancellation lock") = true;
        }

        fn recover_runner_job(&self, runner_job_id: &str) {
            *self
                .recovered_runner_job_id
                .lock()
                .expect("runner job lock") = Some(runner_job_id.to_string());
        }

        fn set_active_staging_jobs(&self, count: usize) {
            self.active_staging_jobs.store(count, Ordering::SeqCst);
        }

        fn fail_observation_retryably_forever(&self) {
            self.retryable_observation_failures
                .store(usize::MAX, Ordering::SeqCst);
        }

        fn fail_observation_retryably(&self, times: usize) {
            self.retryable_observation_failures
                .store(times, Ordering::SeqCst);
        }

        fn fail_observation_non_retryably(&self) {
            self.retryable_observation_failures
                .store(usize::MAX, Ordering::SeqCst);
            self.non_retryable_observation.store(true, Ordering::SeqCst);
        }

        fn cancel_on_observation(&self, observation: usize) {
            self.cancel_after_observations
                .store(observation, Ordering::SeqCst);
        }

        fn observation_calls(&self) -> usize {
            self.observation_calls.load(Ordering::SeqCst)
        }
    }

    impl LabStagingStageOperations for RecordedStageOperations {
        fn validate_recorded_identities(
            &self,
            _request: &LabStagingExecutionRequest,
            _checkpoint: &LabStagingCheckpoint,
        ) -> Result<()> {
            self.record("validate");
            Ok(())
        }

        fn recover_stage(
            &self,
            _request: &LabStagingExecutionRequest,
            checkpoint: &LabStagingCheckpoint,
            intent: &LabStagingStageIntent,
        ) -> Result<Option<LabStagingStageEffect>> {
            assert_eq!(intent.operation_id, checkpoint.operation_id_for_phase());
            let calls = self.calls();
            let recovered = match checkpoint.phase {
                LabStagingPhase::AcceptedMaterializeWorkspace
                    if calls.contains(&"workspace")
                        && checkpoint.workspace_construction_failure.is_none() =>
                {
                    Some(LabStagingStageEffect::Workspace(
                        "snapshot-1".to_string(),
                        "workspace-1".to_string(),
                    ))
                }
                LabStagingPhase::MaterializeRuntime if calls.contains(&"runtime") => {
                    Some(LabStagingStageEffect::Runtime("runtime-1".to_string()))
                }
                LabStagingPhase::HydrateDependencies if calls.contains(&"hydration") => {
                    Some(LabStagingStageEffect::Hydration("hydration-1".to_string()))
                }
                LabStagingPhase::DispatchRunner if calls.contains(&"dispatch") => {
                    Some(LabStagingStageEffect::Dispatch("runner-job-1".to_string()))
                }
                LabStagingPhase::ObserveRunner if calls.contains(&"observe") => {
                    Some(LabStagingStageEffect::Observe)
                }
                _ => None,
            };
            Ok(recovered)
        }

        fn validate_handoff_identity(
            &self,
            _request: &LabStagingExecutionRequest,
        ) -> Result<Option<LabHandoffHomeboyIdentity>> {
            self.record("handoff-identity");
            if std::mem::take(
                &mut *self
                    .reject_handoff_identity
                    .lock()
                    .expect("handoff identity lock"),
            ) {
                return Err(handoff_identity_error(
                    "lab-1",
                    "homeboy 1.2.3+required",
                    Some("homeboy 1.2.2+stale"),
                    Some("homeboy 1.2.2+stale"),
                ));
            }
            Ok(None)
        }

        fn materialize_workspace(
            &self,
            _request: &LabStagingExecutionRequest,
            _checkpoint: &LabStagingCheckpoint,
            _handoff_identity: Option<LabHandoffHomeboyIdentity>,
            cancellation: &LabStagingCancellationToken,
        ) -> Result<(String, String)> {
            self.record("workspace");
            homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                .time::<_, homeboy_core::Error>(
                    "stage.lab.source_materialization.fixture_probe",
                    || Ok(()),
                )?;
            if self.cancel_during_workspace.swap(false, Ordering::SeqCst) {
                cancellation.cancel();
                let mut error = Error::internal_unexpected("workspace construction cancelled");
                error.details["workspace_sync"] = json!({"cancelled": true});
                error.details["completed_primary_workspace"] =
                    json!({"remote_path": "workspace-1", "status": "materialized"});
                return Err(error);
            }
            if self.cancel_after_workspace.swap(false, Ordering::SeqCst) {
                cancellation.cancel();
            }
            Ok(("snapshot-1".to_string(), "workspace-1".to_string()))
        }

        fn materialize_runtime(
            &self,
            _request: &LabStagingExecutionRequest,
            _checkpoint: &LabStagingCheckpoint,
            _cancellation: &LabStagingCancellationToken,
        ) -> Result<String> {
            self.record("runtime");
            Ok("runtime-1".to_string())
        }

        fn hydrate_dependencies(
            &self,
            _request: &LabStagingExecutionRequest,
            _checkpoint: &LabStagingCheckpoint,
            cancellation: &LabStagingCancellationToken,
        ) -> Result<String> {
            self.record("hydration");
            if std::mem::take(&mut *self.fail_hydration.lock().expect("failure lock")) {
                return Err(Error::internal_unexpected(
                    "simulated partial hydration failure",
                ));
            }
            if std::mem::take(
                &mut *self
                    .cancel_during_hydration
                    .lock()
                    .expect("cancellation lock"),
            ) {
                cancellation.cancel();
            }
            Ok("hydration-1".to_string())
        }

        fn dispatch_runner(
            &self,
            _request: &LabStagingExecutionRequest,
            _checkpoint: &LabStagingCheckpoint,
            _cancellation: &LabStagingCancellationToken,
        ) -> Result<String> {
            self.record("dispatch");
            Ok("runner-job-1".to_string())
        }

        fn observe_runner(
            &self,
            _request: &LabStagingExecutionRequest,
            _checkpoint: &LabStagingCheckpoint,
            runner_job_id: &str,
            cancellation: &LabStagingCancellationToken,
        ) -> Result<()> {
            assert_eq!(runner_job_id, "runner-job-1");
            self.record("observe");
            let observation = self.observation_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let cancel_at = self.cancel_after_observations.load(Ordering::SeqCst);
            if cancel_at != 0 && observation >= cancel_at {
                cancellation.cancel();
            }
            let remaining = self.retryable_observation_failures.load(Ordering::SeqCst);
            if remaining > 0 {
                if remaining != usize::MAX {
                    self.retryable_observation_failures
                        .store(remaining - 1, Ordering::SeqCst);
                }
                let mut error = Error::internal_unexpected("simulated daemon observation outage");
                error.retryable = Some(!self.non_retryable_observation.load(Ordering::SeqCst));
                return Err(error);
            }
            Ok(())
        }

        fn prove_no_runner_admission(&self, _request: &LabStagingExecutionRequest) -> Result<()> {
            self.record("prove-no-admission");
            if self.fail_absence_proof.load(Ordering::SeqCst) {
                return Err(Error::internal_unexpected(
                    "cannot prove runner admission absent",
                ));
            }
            Ok(())
        }

        fn recover_admitted_runner_job(
            &self,
            _request: &LabStagingExecutionRequest,
        ) -> Result<Option<String>> {
            self.record("recover-runner-job");
            Ok(self
                .recovered_runner_job_id
                .lock()
                .expect("runner job lock")
                .clone())
        }

        fn cancel_active_staging_jobs(
            &self,
            _request: &LabStagingExecutionRequest,
        ) -> Result<usize> {
            self.record("cancel-active-staging-jobs");
            Ok(self.active_staging_jobs.swap(0, Ordering::SeqCst))
        }

        fn cancel_and_reconcile_runner_job(
            &self,
            _request: &LabStagingExecutionRequest,
            runner_job_id: &str,
        ) -> Result<()> {
            assert_eq!(runner_job_id, "runner-job-1");
            self.record("cancel-runner-job");
            Ok(())
        }
    }

    fn execution_request() -> LabStagingExecutionRequest {
        let args = vec!["agent-task".to_string(), "run-plan".to_string()];
        LabStagingExecutionRequest {
            recipe: LabStagingRecipe::from_request(
                "attempt-1",
                "lab-1",
                &recipe_request(Some(recipe_command()), &args, HashMap::new()),
            )
            .expect("recipe"),
            durable_agent_task_plan: homeboy_agents::agent_task_scheduler::AgentTaskPlan::new(
                "recipe-plan",
                Vec::new(),
            ),
        }
    }

    #[test]
    fn terminal_receipt_replay_restores_one_durable_cook_completion_intent() {
        use homeboy_agents::agent_task_scheduler::{AgentTaskAggregate, AgentTaskPlan};
        use homeboy_agents::agent_task_service::{
            AgentTaskCookRecipe, AgentTaskCookRecipeAttempt, CookRecipeStore,
        };
        use homeboy_lifecycle_contract::RunExecutionState;

        // This fixture owns the explicit outbox drain below. Register the
        // agents scheduling seam without submitting a second controller job.
        homeboy_agents::agent_task_service::register_terminal_cook_scheduler(Arc::new(|request| {
            assert_eq!(
                request["schema"],
                "homeboy/terminal-cook-continuation-request/v1"
            );
            Ok(
                homeboy_core::daemon::orchestration::WorkIntentReceipt::superseded(
                    serde_json::Map::new(),
                ),
            )
        }));
        // Both production recovery paths must publish completion custody; neither
        // may depend on a later status read or re-observe the remote provider.
        for replay_observer in [false, true] {
            crate::test_support::with_isolated_home(|_| {
                let mut request = execution_request();
                let plan: AgentTaskPlan = serde_json::from_value(json!({
                    "schema": "homeboy/agent-task-plan/v1", "plan_id": "terminal-cook",
                    "tasks": [{"schema": "homeboy/agent-task-request/v1",
                        "task_id": "cook-fixture", "executor": {"backend": "example"},
                        "instructions": "Produce a useful patch."}]
                }))
                .expect("compiled fixture plan");
                request.durable_agent_task_plan = plan.clone();
                let run_id = &request.recipe.run_id;
                let cook_id = "receipt-completion-cook";
                // A succeeded aggregate is one whose outcomes succeeded.
                let outcomes = vec![homeboy_agents::agent_task::AgentTaskOutcome {
                    task_id: "cook-fixture".to_string(),
                    status: homeboy_agents::agent_task::AgentTaskOutcomeStatus::Succeeded,
                    ..Default::default()
                }];
                let aggregate = AgentTaskAggregate {
                    schema: "homeboy/agent-task-aggregate/v1".to_string(),
                    plan_id: plan.plan_id.clone(),
                    totals: homeboy_agents::agent_task_scheduler::AgentTaskAggregateTotals::from_outcomes(1, &outcomes),
                    outcomes,
                    events: Vec::new(),
                    artifact_lineage: Vec::new(),
                    child_runs: Vec::new(),
                    artifact_bindings: Vec::new(),
                    queue: Default::default(),
                };
                assert_eq!(aggregate.status(), RunExecutionState::Succeeded);
                homeboy_agents::agent_task_lifecycle::record_completed_run(
                    &plan,
                    &aggregate,
                    Some(run_id),
                )
                .expect("persist real terminal lifecycle");
                let recipes = CookRecipeStore::from_current_data_root().expect("recipe store");
                recipes
                    .persist_recipe(&AgentTaskCookRecipe {
                        schema: "homeboy/agent-task-cook-recipe/v1".to_string(),
                        cook_id: cook_id.to_string(),
                        attempts: vec![AgentTaskCookRecipeAttempt {
                            lineage: None,
                            attempt: 1,
                            run_id: run_id.clone(),
                            plan,
                        }],
                        promotion_transport: Value::Null,
                        gate_policy: Value::Null,
                        retry_budget: Value::Null,
                        finalization: Value::Null,
                        source_refs: Vec::new(),
                        runtime_generation: "fixture-generation".to_string(),
                        sensitive_mappings: Vec::new(),
                        harvest_context: Default::default(),
                        defaulted_gate_runner: false,
                        preacceptance_fallback: None,
                    })
                    .expect("persist durable Cook recipe");
                let lifecycle = homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .expect("lifecycle store");
                homeboy_agents::agent_task_lifecycle::record_cook_attempt_in_store(
                    &lifecycle, cook_id, 1, run_id,
                )
                .expect("bind exact terminal attempt to Cook");
                let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
                checkpoint.phase = LabStagingPhase::ObserveRunner;
                checkpoint.final_runner_job_id = Some("terminal-job".to_string());
                let receipt = DurableLabTerminalReceipt {
                    schema: "homeboy/durable-lab-terminal-receipt/v1".to_string(),
                    run_id: run_id.clone(),
                    runner_id: request.recipe.runner_id.clone(),
                    runner_job_id: "terminal-job".to_string(),
                    status: "succeeded".to_string(),
                };
                homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
                    run_id,
                    DURABLE_LAB_TERMINAL_RECEIPT_ATTACHMENT_KIND,
                    &receipt,
                )
                .expect("persist terminal receipt before interrupted completion");
                let dispatch = DurableLabDispatchReceipt {
                    schema: "homeboy/durable-lab-dispatch-receipt/v1".to_string(),
                    run_id: run_id.clone(),
                    runner_id: request.recipe.runner_id.clone(),
                    recipe_digest: canonical_digest(&request.recipe).unwrap(),
                    workspace_attachment_digest: "workspace".to_string(),
                    runtime_attachment_digest: "runtime".to_string(),
                    hydration_attachment_digest: "hydration".to_string(),
                    daemon_lease_id: Some("fixture-lease".to_string()),
                    reservation_job_id: Some("fixture-reservation".to_string()),
                    runner_job_id: "terminal-job".to_string(),
                    remote_workspace: "/runner/fixture".to_string(),
                    remote_command: vec!["homeboy".to_string()],
                    workload_identity: "fixture-workload".to_string(),
                    homeboy_handoff_execution_evidence: None,
                };
                homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
                    run_id,
                    DURABLE_LAB_DISPATCH_RECEIPT_ATTACHMENT_KIND,
                    &dispatch,
                )
                .expect("persist dispatch identity");
                let replay = || {
                    if replay_observer {
                        ProductionLabStagingOperations
                            .observe_runner(
                                &request,
                                &checkpoint,
                                "terminal-job",
                                &LabStagingCancellationToken::default(),
                            )
                            .expect("replay terminal observer without remote access");
                    } else {
                        assert!(matches!(
                            ProductionLabStagingOperations
                                .recover_stage(
                                    &request,
                                    &checkpoint,
                                    &checkpoint.intent_for_current_action(),
                                )
                                .expect("recover interrupted terminal effect"),
                            Some(LabStagingStageEffect::Observe)
                        ));
                    }
                };
                replay();
                let record = homeboy_agents::agent_task_lifecycle::exact_record(run_id).unwrap();
                let work = record.cook_continuation_work().expect("continuation work");
                assert!(matches!(
                    work.stage,
                    homeboy_agents::agent_task_lifecycle::CookContinuationStage::Pending { .. }
                ));
                assert_eq!(work.cook_id, *cook_id);
                replay();
                let scheduled = std::cell::Cell::new(0);
                homeboy_core::daemon::orchestration::drain_work_intents_with(|intent| {
                    assert_eq!(intent.run_id, *run_id);
                    assert_eq!(intent.payload["cook_id"], cook_id);
                    scheduled.set(scheduled.get() + 1);
                    homeboy_core::daemon::orchestration::WorkIntentReceipt::scheduled(
                        "completion-owner",
                    )
                })
                .expect("consume real durable completion intent");
                assert_eq!(scheduled.get(), 1);
                assert_eq!(
                    homeboy_core::daemon::orchestration::drain_work_intents_with(|_| {
                        panic!("receipt replay must not duplicate completed scheduling")
                    })
                    .unwrap()["scheduled"],
                    json!([])
                );
                assert_eq!(
                    homeboy_agents::agent_task_lifecycle::exact_record(run_id)
                        .unwrap()
                        .state(),
                    homeboy_lifecycle_contract::RunExecutionState::Succeeded
                );
            });
        }
    }

    #[test]
    fn new_handoff_recipe_pins_the_controller_homeboy_build_identity() {
        let args = vec!["agent-task".to_string(), "run-plan".to_string()];
        let recipe = LabStagingRecipe::from_request(
            "attempt-identity",
            "lab-1",
            &recipe_request(Some(recipe_command()), &args, HashMap::new()),
        )
        .expect("recipe");

        assert_eq!(
            recipe.required_homeboy_build_identity,
            homeboy_product_identity::build_identity().display
        );
    }

    #[test]
    fn legacy_handoff_identity_evidence_remains_readable() {
        let identity: LabHandoffHomeboyIdentity = serde_json::from_value(json!({
            "requested_build_identity": "homeboy 1.2.3+required",
            "configured_command_build_identity": "homeboy 1.2.3+required",
            "daemon_build_identity": "homeboy 1.2.3+required",
            "executed_command_build_identity": null,
        }))
        .expect("legacy handoff identity");

        assert_eq!(identity.controller_build_identity, None);
        assert_eq!(
            identity.compatibility,
            RuntimeSetCompatibility::UnknownLegacy
        );
    }

    #[test]
    fn post_dispatch_execution_evidence_links_the_authoritative_record() {
        use homeboy_core::runner_execution_envelope::{
            BinaryProvenance, OrchestrationTargetProvenance, RunnerExecutionRecord,
        };

        let binary = |owner: &str| BinaryProvenance {
            owner: owner.to_string(),
            path: None,
            version: None,
            build_identity: Some("homeboy 1.2.3+required".to_string()),
        };
        let record = RunnerExecutionRecord::in_flight("execution-1", "lab-1", "daemon")
            .with_job_id("runner-job-1")
            .with_orchestration_provenance(Some(OrchestrationTargetProvenance::new(
                "lab-1",
                binary("controller"),
                binary("daemon"),
                binary("command"),
            )));
        let evidence = handoff_execution_evidence_from_record(&record, "runner-job-1")
            .expect("matching admitted execution record");

        let value = serde_json::to_value(evidence).expect("serialize");
        assert_eq!(value["execution_record_id"], "execution-1");
        assert_eq!(value["command_build_identity"], "homeboy 1.2.3+required");
    }

    #[test]
    fn automatic_handoff_refresh_never_allows_a_downgrade() {
        let options = handoff_refresh_options(
            "lab-identity".to_string(),
            crate::HomeboyBinaryRefreshMode::Materialize,
            "homeboy 1.2.3+required",
        );

        assert!(!options.allow_downgrade);
        assert_eq!(options.git_ref.as_deref(), Some("v1.2.3"));
    }

    fn convergence_runner(allowed: bool) -> crate::Runner {
        serde_json::from_value(json!({
            "kind": "ssh",
            // Raw exec permission never implies convergence permission.
            "policy": { "allow_raw_exec": true, "allow_homeboy_convergence": allowed },
        }))
        .expect("runner")
    }

    fn stable_runtime(
        version: &str,
        contracts: impl IntoIterator<Item = (&'static str, u32)>,
    ) -> homeboy_upgrade::upgrade::update_check::AllowedStableRuntime {
        homeboy_upgrade::upgrade::update_check::AllowedStableRuntime {
            version: version.to_string(),
            compatibility: Some(
                homeboy_upgrade::upgrade::update_check::RuntimeCompatibility {
                    schema: "homeboy/runtime-compatibility/v1".to_string(),
                    required_contracts: contracts
                        .into_iter()
                        .map(|(id, version)| (id.to_string(), version))
                        .collect(),
                },
            ),
        }
    }

    fn convergence_status(daemon_identity: &str) -> crate::RunnerStatusReport {
        crate::RunnerStatusReport {
            runner_id: "lab-identity".to_string(),
            connected: true,
            state: crate::RunnerSessionState::Connected,
            session: Some(crate::RunnerSession {
                runner_id: "lab-identity".to_string(),
                mode: crate::RunnerTunnelMode::DirectSsh,
                role: crate::RunnerSessionRole::Controller,
                server_id: None,
                controller_id: None,
                broker_url: None,
                remote_daemon_address: None,
                local_port: None,
                local_url: None,
                tunnel_pid: None,
                tunnel_process_start_identity: None,
                proxy_forward: None,
                remote_daemon_pid: None,
                remote_daemon_lease_id: None,
                homeboy_version: "test".to_string(),
                homeboy_build_identity: Some(daemon_identity.to_string()),
                machine_id: None,
                connected_at: "now".to_string(),
                worker_identity: None,
                worker_pid: None,
                last_seen_at: None,
            }),
            configured_job_binary_build_identity: None,
            stale_daemon: None,
            daemon_freshness: Some(homeboy_core::daemon::DaemonFreshnessReport {
                fresh: false,
                stale_reason_code: Some(
                    homeboy_core::daemon::DaemonStaleReasonCode::LabContractVersionMismatch,
                ),
                restartable: false,
                lease_id: Some("known-lease".to_string()),
                pid: Some(1234),
                recovery_evidence: None,
                ownership_evidence: Some("reachable daemon lease and PID verified".to_string()),
                daemon_version: None,
                daemon_build_identity: Some(daemon_identity.to_string()),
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
            active_job_state: crate::RunnerActiveJobState::Available,
            active_job_source: None,
            active_job_error: None,
            recent_observation_failure: None,
            session_path: "/tmp/lab-identity.json".to_string(),
        }
    }

    fn admission_label(admission: RuntimeSetAdmission) -> String {
        match admission {
            RuntimeSetAdmission::Ready(compatibility) => format!("ready:{compatibility:?}"),
            RuntimeSetAdmission::Converge => "converge".to_string(),
            RuntimeSetAdmission::RefuseControllerUpgrade => "refuse_controller_upgrade".to_string(),
            RuntimeSetAdmission::RefuseRuntime => "refuse_runtime".to_string(),
        }
    }

    #[test]
    fn runtime_set_admission_decides_each_handoff_runtime_case() {
        let policy = |enforce_latest_stable, controller_is_source_build, allow_convergence| {
            RuntimeSetPolicy {
                enforce_latest_stable,
                controller_is_source_build,
                allow_convergence,
            }
        };
        // The handoff identity gate: no stable enforcement, no convergence.
        let handoff = policy(false, true, false);
        let required = "homeboy 1.2.3+required";
        let cases = [
            (
                "two stable releases behind refuses before dispatch",
                "homeboy 1.2.0",
                Some(stable_runtime("1.2.2", [("wire", 2)])),
                "homeboy 1.2.0",
                Some("homeboy 1.2.1+daemon"),
                Some("homeboy 1.2.1+daemon"),
                policy(true, false, true),
                "refuse_controller_upgrade",
            ),
            (
                "incompatible newer stable contracts refuse before dispatch",
                "homeboy 1.1.9",
                Some(stable_runtime("1.2.0", [("snapshot", 2)])),
                "homeboy 1.1.9",
                Some("homeboy 1.1.9"),
                Some("homeboy 1.1.9"),
                policy(true, false, true),
                "refuse_controller_upgrade",
            ),
            (
                "one minor behind with compatible contracts is admitted",
                "homeboy 1.1.9",
                Some(stable_runtime("1.2.0", [("provider", 1), ("snapshot", 1)])),
                "homeboy 1.1.9",
                Some("homeboy 1.1.9"),
                Some("homeboy 1.1.9"),
                policy(true, false, true),
                "ready:Exact",
            ),
            (
                "source controller does not guess a stable upgrade",
                "homeboy 1.2.2+source",
                None,
                "homeboy 1.2.2+source",
                Some("homeboy 1.2.2+source"),
                Some("homeboy 1.2.2+source"),
                policy(true, true, false),
                "ready:Exact",
            ),
            (
                "offline controller does not guess a stable upgrade",
                "homeboy 1.2.2+source",
                None,
                "homeboy 1.2.2+source",
                Some("homeboy 1.2.2+source"),
                Some("homeboy 1.2.2+source"),
                policy(true, false, false),
                "ready:Exact",
            ),
            (
                "resumed controller build drift does not strand the pinned runner",
                "homeboy 1.2.3+resumed-controller",
                None,
                "homeboy 1.2.3+pinned-controller",
                Some("homeboy 1.2.3+pinned-controller"),
                Some("homeboy 1.2.3+pinned-controller"),
                policy(true, true, true),
                "ready:Exact",
            ),
            (
                "an older daemon build is contract compatible",
                "homeboy 1.2.3+controller",
                None,
                "homeboy 1.2.3+controller",
                Some("homeboy 1.2.3+controller"),
                Some("homeboy 1.2.3+stale-daemon"),
                policy(true, true, false),
                "ready:ContractCompatible",
            ),
            (
                "incompatible runtime converges when policy allows",
                "homeboy 1.2.2+requested",
                Some(stable_runtime("1.2.2", [])),
                "homeboy 1.2.2+requested",
                Some("homeboy 1.1.9+runner"),
                Some("homeboy 1.1.9+daemon"),
                policy(true, false, true),
                "converge",
            ),
            (
                "incompatible runtime is refused when policy forbids convergence",
                "homeboy 1.2.2+requested",
                Some(stable_runtime("1.2.2", [])),
                "homeboy 1.2.2+requested",
                Some("homeboy 1.1.9+runner"),
                Some("homeboy 1.1.9+daemon"),
                policy(true, false, false),
                "refuse_runtime",
            ),
            // #9626: a controller-owned handoff can run before any daemon
            // attached; the command binary alone stays authoritative.
            (
                "matching command is admitted while daemon identity is unavailable",
                required,
                None,
                required,
                Some(required),
                None,
                handoff,
                "ready:Exact",
            ),
            (
                "stale command binary is refused even when the daemon is absent",
                required,
                None,
                required,
                Some("homeboy 1.2.2+stale"),
                None,
                handoff,
                "refuse_runtime",
            ),
            (
                "unreported command binary is refused",
                required,
                None,
                required,
                None,
                None,
                handoff,
                "refuse_runtime",
            ),
        ];

        for (case, controller, latest, requested, configured, daemon, policy, expected) in cases {
            assert_eq!(
                admission_label(runtime_set_admission(
                    controller,
                    latest.as_ref(),
                    requested,
                    configured,
                    daemon,
                    policy,
                )),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn handoff_convergence_refreshes_only_a_stale_command_binary_under_policy() {
        let required = "homeboy 1.2.3+required";
        let stale = "homeboy 1.2.2+stale";
        let lease_ambiguous = |status: &mut crate::RunnerStatusReport| {
            let freshness = status.daemon_freshness.as_mut().expect("freshness");
            freshness.stale_reason_code =
                Some(homeboy_core::daemon::DaemonStaleReasonCode::LeaseMissing);
            freshness.lease_id = None;
            freshness.pid = None;
        };
        let busy = |status: &mut crate::RunnerStatusReport| {
            status.active_jobs.push(
                serde_json::from_value(json!({
                    "runner_id": "lab-identity",
                    "job_id": "owned-job",
                    "operation": "runner.exec",
                    "source": "direct-daemon",
                    "kind": "test",
                    "status": "running",
                    "command": "homeboy test",
                    "started_at_ms": 0,
                    "updated_at_ms": 0,
                    "elapsed_ms": 0,
                    "heartbeat_age_ms": 0
                }))
                .expect("active runner job"),
            );
        };
        let unchanged = |_: &mut crate::RunnerStatusReport| {};
        let cases: [(
            &str,
            bool,
            &str,
            &dyn Fn(&mut crate::RunnerStatusReport),
            Option<&str>,
            Option<&str>,
            &str,
        ); 7] = [
            (
                "exact runtime skips convergence",
                true,
                required,
                &unchanged,
                Some(required),
                Some(required),
                "ready",
            ),
            (
                "an older daemon build needs no convergence",
                true,
                stale,
                &unchanged,
                Some(required),
                Some(stale),
                "ready",
            ),
            (
                "a busy older daemon keeps its generation",
                true,
                stale,
                &busy,
                Some(required),
                Some(stale),
                "ready",
            ),
            (
                "a lease-ambiguous older daemon is left alone",
                true,
                stale,
                &lease_ambiguous,
                Some(required),
                Some(stale),
                "ready",
            ),
            (
                "a stale job binary converges before provider work",
                true,
                required,
                &unchanged,
                Some(stale),
                Some(required),
                "refresh:materialize",
            ),
            (
                "a lease-ambiguous daemon refuses convergence",
                true,
                stale,
                &lease_ambiguous,
                Some(stale),
                Some(stale),
                "refuse",
            ),
            (
                "convergence disallowed by policy refuses",
                false,
                stale,
                &unchanged,
                Some(stale),
                Some(stale),
                "refuse",
            ),
        ];

        for (case, allowed, status_identity, mutate, configured, daemon, expected) in cases {
            let mut status = convergence_status(status_identity);
            mutate(&mut status);
            let action = handoff_convergence_action(
                &convergence_runner(allowed),
                &status,
                required,
                configured,
                daemon,
                "/runner/homeboy",
            );
            let label = match action {
                HandoffConvergenceAction::Ready => "ready",
                HandoffConvergenceAction::Refuse => "refuse",
                HandoffConvergenceAction::Refresh(crate::HomeboyBinaryRefreshMode::Materialize) => {
                    "refresh:materialize"
                }
                HandoffConvergenceAction::Refresh(_) => "refresh:other",
            };
            assert_eq!(label, expected, "{case}");
        }
    }

    #[test]
    fn stale_or_incompatible_runner_identity_fails_closed_with_one_immutable_recovery() {
        let error = handoff_identity_error(
            "lab-identity",
            "homeboy 1.2.3+required",
            Some("homeboy 1.2.2+stale"),
            Some("homeboy 1.2.2+stale"),
        );

        assert_eq!(error.code.as_str(), "validation.invalid_argument");
        assert!(
            error.message.contains("before workspace materialization"),
            "unexpected staging admission error: {error:?}"
        );
        assert!(!error.message.contains("warning"));
        let recovery = error.details["tried"]
            .as_array()
            .expect("one recovery command");
        assert_eq!(recovery.len(), 1);
        assert_eq!(
            recovery[0],
            "homeboy runner refresh-homeboy lab-identity --ref v1.2.3"
        );
        assert_eq!(
            error.details["homeboy_handoff_identity"]["configured_command_build_identity"],
            "homeboy 1.2.2+stale"
        );
        assert_eq!(
            error.details["homeboy_handoff_identity"]["daemon_build_identity"],
            "homeboy 1.2.2+stale"
        );
        assert_eq!(
            error.details["homeboy_handoff_identity"]["executed_command_build_identity"],
            serde_json::Value::Null
        );
        let recovery: homeboy_agents::agent_task_lifecycle::AgentTaskLabRuntimeRecovery =
            serde_json::from_value(error.details["lab_handoff_runtime_recovery"].clone())
                .expect("typed runtime recovery");
        assert!(recovery.is_valid());
        assert_eq!(
            recovery.command(),
            "homeboy runner refresh-homeboy lab-identity --ref v1.2.3"
        );
    }

    #[test]
    fn daemon_admission_errors_preserve_the_pre_provider_replay_boundary() {
        let error = lab_daemon_admission_error(Error::validation_invalid_argument(
            "controller_daemon",
            "lease publication failed",
            None,
            None,
        ));

        assert_eq!(
            error.details["lab_daemon_admission"]["phase"],
            "pre_provider"
        );
        assert_eq!(
            error.details["lab_daemon_admission"]["provider_budget_consumed"],
            false
        );
        assert!(
            error.details["lab_daemon_admission"]["preserved_invocation"]
                .as_str()
                .is_some_and(|invocation| !invocation.is_empty())
        );
    }

    #[test]
    fn incompatible_handoff_identity_is_rejected_before_workspace_materialization() {
        crate::test_support::with_isolated_home(|_| {
            let operations = Arc::new(RecordedStageOperations::default());
            operations.reject_handoff_identity_once();
            let adapter = StageExecutionAdapter::new(operations.clone());
            let error = adapter
                .execute_with_checkpoint(
                    &execution_request(),
                    LabStagingCheckpoint::initial(&envelope()),
                    &LabStagingCancellationToken::default(),
                    |_| Ok(()),
                )
                .expect_err("stale runner identity must reject the staging operation");

            assert!(error.message.contains("before workspace materialization"));
            assert_eq!(operations.calls(), ["validate", "handoff-identity"]);
        });
    }

    #[test]
    fn adapter_recovers_after_each_effect_before_completion_without_repeating_side_effects() {
        crate::test_support::with_isolated_home(|_| {
            // Odd persistence calls store intent. Even calls store the completion
            // checkpoint, so crashing on each even call exercises every exact-once
            // window after an injected side effect.
            for crash_after in [2, 4, 6, 8, 10] {
                let operations = Arc::new(RecordedStageOperations::default());
                let adapter = StageExecutionAdapter::new(operations.clone());
                let request = execution_request();
                let token = LabStagingCancellationToken::default();
                let mut persisted = Vec::new();
                let interrupted = adapter.execute_with_checkpoint(
                    &request,
                    LabStagingCheckpoint::initial(&envelope()),
                    &token,
                    |checkpoint| {
                        if persisted.len() + 1 == crash_after {
                            Err(Error::internal_unexpected("simulated controller crash"))
                        } else {
                            persisted.push(checkpoint.clone());
                            Ok(())
                        }
                    },
                );
                assert!(
                    interrupted.is_err(),
                    "crash point {crash_after} must interrupt"
                );
                let checkpoint = persisted.last().expect("checkpoint before crash").clone();
                let completed = adapter
                    .execute_with_checkpoint(&request, checkpoint, &token, |checkpoint| {
                        persisted.push(checkpoint.clone());
                        Ok(())
                    })
                    .unwrap_or_else(|error| panic!("resume after crash {crash_after}: {error:?}"));

                assert_eq!(completed.phase, LabStagingPhase::Completed);
                assert_eq!(
                    operations
                        .calls()
                        .into_iter()
                        .filter(|call| !matches!(*call, "validate" | "handoff-identity"))
                        .collect::<Vec<_>>(),
                    ["workspace", "runtime", "hydration", "dispatch", "observe"]
                );
                assert_eq!(
                    persisted
                        .iter()
                        .map(|checkpoint| checkpoint.phase.clone())
                        .collect::<Vec<_>>(),
                    [
                        LabStagingPhase::AcceptedMaterializeWorkspace,
                        LabStagingPhase::MaterializeRuntime,
                        LabStagingPhase::MaterializeRuntime,
                        LabStagingPhase::HydrateDependencies,
                        LabStagingPhase::HydrateDependencies,
                        LabStagingPhase::DispatchRunner,
                        LabStagingPhase::DispatchRunner,
                        LabStagingPhase::ObserveRunner,
                        LabStagingPhase::ObserveRunner,
                        LabStagingPhase::Completed,
                    ]
                );
            }
        });
    }

    #[test]
    fn lab_staging_probes_identity_once_per_operation() {
        crate::test_support::with_isolated_home(|home| {
            let binary = home.path().join("homeboy");
            let calls = home.path().join("identity-calls");
            homeboy_test_support::write_executable(&binary, format!(
                "#!/bin/sh\necho probe >> '{}'\necho '{{\"version\":\"1.2.3\",\"display\":\"homeboy 1.2.3+first\"}}'\n", calls.display()), 0o755).unwrap();
            homeboy_core::server::create(
                r#"{"id":"identity-lab","host":"localhost","user":"test"}"#,
                false,
            )
            .unwrap();
            let runner = serde_json::from_value(json!({
                "id": "identity-lab", "kind": "ssh", "server_id": "identity-lab"
            }))
            .unwrap();
            let operations = RecordedStageOperations {
                identity_probe: Some((runner, binary.display().to_string())),
                ..Default::default()
            };
            let adapter = StageExecutionAdapter::new(Arc::new(operations));
            let request = execution_request();
            submit_recipe_run(&request.recipe.run_id);
            for staging in 1..=2 {
                adapter
                    .execute_with_checkpoint(
                        &request,
                        LabStagingCheckpoint::initial(&envelope()),
                        &LabStagingCancellationToken::default(),
                        |_| Ok(()),
                    )
                    .unwrap();
                assert_eq!(
                    std::fs::read_to_string(&calls).unwrap().lines().count(),
                    staging
                );
                let spans = homeboy_core::observation::ObservationStore::open_initialized()
                    .unwrap()
                    .phase_spans(&request.recipe.run_id)
                    .unwrap()
                    .spans;
                assert_eq!(
                    spans
                        .iter()
                        .filter(|span| span.id == "resolve.readonly_probe.runner_homeboy_identity")
                        .count(),
                    staging
                );
            }
        });
    }

    #[test]
    fn lab_staging_resume_and_offload_timings_are_read_from_sqlite() {
        crate::test_support::with_isolated_home(|_| {
            let request = execution_request();
            submit_recipe_run(&request.recipe.run_id);
            let adapter = StageExecutionAdapter::new(Arc::new(RecordedStageOperations::default()));
            let token = LabStagingCancellationToken::default();
            let mut saved = LabStagingCheckpoint::initial(&envelope());
            record_checkpointed_lifecycle_phase(&request, &saved).unwrap();
            let mut writes = 0;
            assert!(adapter
                .execute_with_checkpoint(&request, saved.clone(), &token, |checkpoint| {
                    writes += 1;
                    if writes == 6 {
                        return Err(Error::internal_unexpected(
                            "controller interrupted after hydration",
                        ));
                    }
                    saved = checkpoint.clone();
                    record_checkpointed_lifecycle_phase(&request, checkpoint)
                })
                .is_err());
            let original_start = saved.phase_started_at.clone().unwrap();
            // Resume from serialized recovery state, not an in-memory timing report.
            let resumed = serde_json::from_value(serde_json::to_value(&saved).unwrap()).unwrap();
            let completed = adapter
                .execute_with_checkpoint(&request, resumed, &token, |checkpoint| {
                    record_checkpointed_lifecycle_phase(&request, checkpoint)
                })
                .unwrap();
            assert_eq!(completed.phase, LabStagingPhase::Completed);
            assert!(completed.phase_started_at.is_none());
            let store = homeboy_core::observation::ObservationStore::open_initialized().unwrap();
            let spans = store.phase_spans(&request.recipe.run_id).unwrap().spans;
            // Sub-phases timed inside staging operations share the run timeline.
            assert!(spans
                .iter()
                .any(|span| span.id == "stage.lab.source_materialization.fixture_probe"));
            for phase in [
                "workspace",
                "runtime",
                "hydration",
                "dispatch",
                "observe",
                "source_materialization",
                "runtime_staging",
                "dependency_hydration",
                "runner_dispatch",
            ] {
                let id = format!("stage.lab.{phase}");
                let matching = spans
                    .iter()
                    .filter(|span| span.id == id)
                    .collect::<Vec<_>>();
                assert_eq!(matching.len(), 1, "{id}");
                assert!(matching[0].duration_ms.is_some());
            }
            for phase in [
                "stage.lab.recover_checkpoint",
                "stage.lab.persist_checkpoint",
            ] {
                assert!(
                    spans
                        .iter()
                        .any(|span| span.id == phase && span.duration_ms.is_some()),
                    "{phase}"
                );
            }
            let hotspots = homeboy_core::performance_hotspots::phase_hotspots(
                &store,
                &homeboy_core::performance_hotspots::PhaseHotspotQuery {
                    kind: Some("agent-task".to_string()),
                    last: 10,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(hotspots
                .phases
                .iter()
                .any(|phase| phase.phase == "stage.lab.hydration"));
            assert!(hotspots
                .phases
                .iter()
                .any(|phase| phase.phase == "stage.lab.dependency_hydration"));
            let start = chrono::DateTime::parse_from_rfc3339(&original_start).unwrap();
            let hydration = spans
                .iter()
                .find(|span| span.id == "stage.lab.hydration")
                .unwrap();
            assert_eq!(
                hydration.started_at,
                start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            );
        });
    }

    #[test]
    fn checkpointed_runtime_stage_updates_the_persisted_parent_progress() {
        crate::test_support::with_isolated_home(|_| {
            let request = execution_request();
            submit_recipe_run(&request.recipe.run_id);
            let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
            checkpoint.phase = LabStagingPhase::MaterializeRuntime;
            checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
            checkpoint.workspace_id = Some("/runner/workspaces/attempt-1".to_string());

            record_checkpointed_lifecycle_phase(&request, &checkpoint)
                .expect("project checkpointed runtime stage");

            let record =
                homeboy_agents::agent_task_lifecycle::reconcile_status(&request.recipe.run_id)
                    .expect("persisted parent run");
            assert_eq!(
                record.runner_phase().phase.as_deref(),
                Some("runtime_staging")
            );
            assert_eq!(
                record.runner_phase().phase_activity.as_deref(),
                Some("Homeboy runtime_staging")
            );
            assert_eq!(
                record.remote_workspace(),
                Some("/runner/workspaces/attempt-1")
            );
        });
    }

    #[test]
    fn adapter_resume_continues_unadmitted_stages_without_cancellation() {
        crate::test_support::with_isolated_home(|_| {
            submit_recipe_run(&execution_request().recipe.run_id);
            for phase in [
                LabStagingPhase::AcceptedMaterializeWorkspace,
                LabStagingPhase::MaterializeRuntime,
                LabStagingPhase::HydrateDependencies,
                LabStagingPhase::DispatchRunner,
            ] {
                for declared in [false, true] {
                    if phase == LabStagingPhase::DispatchRunner && declared {
                        continue;
                    }
                    let operations = Arc::new(RecordedStageOperations::default());
                    let result = resume_staging_phase(operations.clone(), phase.clone(), declared)
                        .expect("resume unadmitted stage");
                    assert_eq!(result.phase, LabStagingPhase::Completed);
                    let calls = operations.calls();
                    assert!(!calls.contains(&"cancel-active-staging-jobs"));
                    assert!(!calls.contains(&"cancel-runner-job"));
                    assert!(!calls.contains(&"prove-no-admission"));
                    assert_eq!(calls.iter().filter(|&&call| call == "dispatch").count(), 1);
                }
            }
        });
    }

    fn resume_staging_phase(
        operations: Arc<RecordedStageOperations>,
        phase: LabStagingPhase,
        declared: bool,
    ) -> Result<LabStagingCheckpoint> {
        let request = execution_request();
        let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
        if phase != LabStagingPhase::AcceptedMaterializeWorkspace {
            checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
            checkpoint.workspace_id = Some("workspace-1".to_string());
        }
        if matches!(
            phase,
            LabStagingPhase::HydrateDependencies | LabStagingPhase::DispatchRunner
        ) {
            checkpoint.runtime_id = Some("runtime-1".to_string());
        }
        if phase == LabStagingPhase::DispatchRunner {
            checkpoint.hydration_id = Some("hydration-1".to_string());
        }
        checkpoint.phase = phase;
        if declared {
            checkpoint.stage_intent = Some(checkpoint.intent_for_current_action());
        }
        checkpoint.validate().expect("valid resume checkpoint");
        let harness = ControllerJobHarness::new(
            Arc::new(LabStagingDispatchDriver),
            serde_json::to_value(envelope()).expect("envelope"),
        )
        .expect("controller harness");
        StageExecutionAdapter::new(operations).resume(
            &request,
            checkpoint,
            LabStagingCancellationToken::default(),
            harness.handle(),
        )
    }

    #[test]
    fn adapter_resume_dispatch_intent_requires_proven_absence() {
        crate::test_support::with_isolated_home(|_| {
            submit_recipe_run(&execution_request().recipe.run_id);
            for absence_fails in [false, true] {
                let operations = Arc::new(RecordedStageOperations::default());
                operations
                    .fail_absence_proof
                    .store(absence_fails, Ordering::SeqCst);
                let result =
                    resume_staging_phase(operations.clone(), LabStagingPhase::DispatchRunner, true);
                if absence_fails {
                    assert_eq!(
                        result.expect_err("uncertain admission").retryable,
                        Some(true)
                    );
                } else {
                    assert_eq!(
                        result.expect("safe redispatch").phase,
                        LabStagingPhase::Completed
                    );
                }
                let calls = operations.calls();
                assert!(calls.contains(&"cancel-active-staging-jobs"));
                assert!(calls.contains(&"prove-no-admission"));
                assert_eq!(
                    calls.iter().filter(|&&call| call == "dispatch").count(),
                    usize::from(!absence_fails)
                );
            }
        });
    }

    #[test]
    fn adapter_resume_does_not_redispatch_discovered_jobs() {
        crate::test_support::with_isolated_home(|_| {
            submit_recipe_run(&execution_request().recipe.run_id);
            for recorded in [false, true] {
                let operations = Arc::new(RecordedStageOperations::default());
                if recorded {
                    operations.recover_runner_job("runner-job-1");
                } else {
                    operations.set_active_staging_jobs(1);
                }
                let result =
                    resume_staging_phase(operations.clone(), LabStagingPhase::DispatchRunner, true);
                if recorded {
                    assert_eq!(
                        result.expect("observe recovered job").phase,
                        LabStagingPhase::Completed
                    );
                } else {
                    assert_eq!(
                        result.expect_err("cancelled discovered job").retryable,
                        Some(true)
                    );
                }
                assert!(!operations.calls().contains(&"dispatch"));
            }
        });
    }

    /// Cancellation reaches the runner job through the checkpoint or through
    /// recovery, and otherwise needs stopped staging jobs or proven absence.
    #[test]
    fn adapter_cancellation_finds_the_child_or_proves_there_is_none() {
        let initial = LabStagingCheckpoint::initial(&envelope());
        let accepted = observe_checkpoint();
        let mut dispatching = observe_checkpoint();
        dispatching.phase = LabStagingPhase::DispatchRunner;
        dispatching.final_runner_job_id = None;
        let mut intended = dispatching.clone();
        intended.stage_intent = Some(intended.intent_for_current_action());
        let idle = |_: &RecordedStageOperations| {};
        let recorded_child =
            |operations: &RecordedStageOperations| operations.recover_runner_job("runner-job-1");
        let hydrating =
            |operations: &RecordedStageOperations| operations.set_active_staging_jobs(1);
        let unprovable = |operations: &RecordedStageOperations| {
            operations.fail_absence_proof.store(true, Ordering::SeqCst)
        };
        let cases: [(
            &str,
            LabStagingCheckpoint,
            &dyn Fn(&RecordedStageOperations),
            &[&str],
            bool,
        ); 5] = [
            (
                "nothing admitted before dispatch",
                initial.clone(),
                &idle,
                &[
                    "recover-runner-job",
                    "cancel-active-staging-jobs",
                    "prove-no-admission",
                ],
                true,
            ),
            (
                "active hydration child",
                initial,
                &hydrating,
                &["recover-runner-job", "cancel-active-staging-jobs"],
                true,
            ),
            (
                "child accepted before checkpoint binding",
                dispatching,
                &recorded_child,
                &["recover-runner-job", "cancel-runner-job"],
                true,
            ),
            (
                "dispatch intent without a provable outcome",
                intended,
                &unprovable,
                &[
                    "recover-runner-job",
                    "cancel-active-staging-jobs",
                    "prove-no-admission",
                ],
                false,
            ),
            (
                "accepted child",
                accepted,
                &idle,
                &["cancel-runner-job"],
                true,
            ),
        ];
        for (case, checkpoint, arrange, expected, confirmed) in cases {
            let operations = Arc::new(RecordedStageOperations::default());
            arrange(&operations);

            let result = StageExecutionAdapter::new(operations.clone())
                .cancel(&execution_request(), &checkpoint);

            match result {
                Ok(()) => assert!(confirmed, "{case}: uncertain cancellation was confirmed"),
                Err(error) => assert!(
                    !confirmed && error.message.contains("cannot prove"),
                    "{case}: {error:?}"
                ),
            }
            assert_eq!(
                operations.calls(),
                [&["validate"], expected].concat(),
                "{case}"
            );
        }
    }

    #[test]
    fn partial_or_cancelled_hydration_does_not_advance_the_checkpoint() {
        crate::test_support::with_isolated_home(|_| {
            for cancelled in [false, true] {
                let operations = Arc::new(RecordedStageOperations::default());
                if cancelled {
                    operations.cancel_during_hydration_once();
                } else {
                    operations.fail_hydration_once();
                }
                let adapter = StageExecutionAdapter::new(operations.clone());
                let request = execution_request();
                let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
                checkpoint.phase = LabStagingPhase::HydrateDependencies;
                checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
                checkpoint.workspace_id = Some("workspace-1".to_string());
                checkpoint.runtime_id = Some("runtime-1".to_string());
                let mut persisted = Vec::new();
                assert!(adapter
                    .execute_with_checkpoint(
                        &request,
                        checkpoint,
                        &LabStagingCancellationToken::default(),
                        |next| {
                            persisted.push(next.clone());
                            Ok(())
                        },
                    )
                    .is_err());
                assert_eq!(persisted.len(), 2);
                assert!(persisted.iter().all(|checkpoint| {
                    checkpoint.phase == LabStagingPhase::HydrateDependencies
                        && checkpoint.stage_intent.is_some()
                }));
                assert!(persisted[1].phase_started_at.is_none());
                assert_eq!(operations.calls(), ["validate", "hydration"]);
            }
        });
    }

    #[test]
    fn cancellation_inside_workspace_preserves_custody() {
        crate::test_support::with_isolated_home(|_| {
            let operations = Arc::new(RecordedStageOperations::default());
            operations
                .cancel_during_workspace
                .store(true, Ordering::SeqCst);
            let adapter = StageExecutionAdapter::new(operations.clone());
            let mut persisted = Vec::new();
            let token = LabStagingCancellationToken::default();
            let error = adapter
                .execute_with_checkpoint(
                    &execution_request(),
                    LabStagingCheckpoint::initial(&envelope()),
                    &token,
                    |checkpoint| {
                        persisted.push(checkpoint.clone());
                        Ok(())
                    },
                )
                .unwrap_err();
            assert!(token.is_cancelled());
            assert_eq!(error.details["workspace_sync"]["cancelled"], true);
            let last = persisted.last().unwrap();
            assert_eq!(last.phase, LabStagingPhase::AcceptedMaterializeWorkspace);
            assert!(last.stage_intent.is_some());
            assert!(last.phase_started_at.is_none());
            assert_eq!(
                last.workspace_construction_failure
                    .as_ref()
                    .unwrap()
                    .details["completed_primary_workspace"]["remote_path"],
                "workspace-1"
            );
            assert_eq!(
                operations.calls(),
                ["validate", "handoff-identity", "workspace"]
            );
            // A fresh driver cannot treat retained partial effects as absence.
            assert!(adapter
                .execute_with_checkpoint(
                    &execution_request(),
                    last.clone(),
                    &LabStagingCancellationToken::default(),
                    |_| Ok(())
                )
                .is_err());
            assert_eq!(
                operations.calls(),
                ["validate", "handoff-identity", "workspace", "validate"]
            );
        });
    }

    #[test]
    fn completed_workspace_is_checkpointed_before_cancellation_and_never_repeated() {
        crate::test_support::with_isolated_home(|_| {
            let operations = Arc::new(RecordedStageOperations::default());
            operations
                .cancel_after_workspace
                .store(true, Ordering::SeqCst);
            let adapter = StageExecutionAdapter::new(operations.clone());
            let mut last = LabStagingCheckpoint::initial(&envelope());
            assert!(adapter
                .execute_with_checkpoint(
                    &execution_request(),
                    last.clone(),
                    &LabStagingCancellationToken::default(),
                    |checkpoint| {
                        last = checkpoint.clone();
                        Ok(())
                    }
                )
                .is_err());
            assert_eq!(last.phase, LabStagingPhase::MaterializeRuntime);
            assert_eq!(last.workspace_id.as_deref(), Some("workspace-1"));
            assert!(last.stage_intent.is_none());
            assert_eq!(
                operations.calls(),
                ["validate", "handoff-identity", "workspace"]
            );
            let completed = adapter
                .execute_with_checkpoint(
                    &execution_request(),
                    last,
                    &LabStagingCancellationToken::default(),
                    |_| Ok(()),
                )
                .unwrap();
            assert_eq!(completed.phase, LabStagingPhase::Completed);
            assert_eq!(
                operations
                    .calls()
                    .iter()
                    .filter(|call| **call == "workspace")
                    .count(),
                1
            );
        });
    }

    #[test]
    fn expired_workspace_budget_has_no_observation_grace_or_provider_dispatch() {
        crate::test_support::with_isolated_home(|_| {
            let operations = Arc::new(RecordedStageOperations::default());
            let adapter = StageExecutionAdapter::new(operations.clone());
            let mut request = execution_request();
            request
                .durable_agent_task_plan
                .options
                .execution_budget
                .deadline_unix_ms = Some(now_unix_ms().saturating_sub(1));
            let error = adapter
                .execute_with_checkpoint(
                    &request,
                    LabStagingCheckpoint::initial(&envelope()),
                    &LabStagingCancellationToken::default(),
                    |_| Ok(()),
                )
                .unwrap_err();
            assert_eq!(error.details["workspace_sync"]["timed_out"], true);
            assert!(operations.calls().is_empty());
        });
    }

    #[test]
    fn workspace_failure_public_projection_keeps_private_custody_details_private() {
        let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
        checkpoint.workspace_construction_failure = Some(LabWorkspaceConstructionFailure {
            code: "internal.unexpected".to_string(),
            message: "private-construction-diagnostic".to_string(),
            details: json!({
                "completed_primary_workspace": { "source": "private-source-locator" },
                "diagnostic": "private-custody-value",
            }),
        });
        let public = checkpoint.public_projection();
        assert_eq!(
            public["workspace_construction_failure"]["code"],
            "internal.unexpected"
        );
        assert_eq!(
            public["workspace_construction_failure"]["custody_retained"],
            true
        );
        assert!(!public.to_string().contains("private-"));
        let retained = serde_json::to_value(&checkpoint).unwrap();
        assert_eq!(
            retained["workspace_construction_failure"]["details"]["diagnostic"],
            "private-custody-value"
        );
    }

    #[test]
    fn retryable_observation_outage_keeps_the_original_child_recoverable() {
        crate::test_support::with_isolated_home(|_| {
            let operations = Arc::new(RecordedStageOperations::default());
            operations.fail_observation_retryably(2);
            let adapter = StageExecutionAdapter::new(operations.clone());

            let completed = adapter
                .execute_with_checkpoint(
                    &execution_request(),
                    observe_checkpoint(),
                    &LabStagingCancellationToken::default(),
                    |_| Ok(()),
                )
                .expect("retry observation");

            assert_eq!(completed.phase, LabStagingPhase::Completed);
            assert_eq!(
                operations.calls(),
                ["validate", "observe", "observe", "observe"]
            );
        });
    }

    fn observe_checkpoint() -> LabStagingCheckpoint {
        let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
        checkpoint.phase = LabStagingPhase::ObserveRunner;
        checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
        checkpoint.workspace_id = Some("workspace-1".to_string());
        checkpoint.runtime_id = Some("runtime-1".to_string());
        checkpoint.hydration_id = Some("hydration-1".to_string());
        checkpoint.final_runner_job_id = Some("runner-job-1".to_string());
        checkpoint
    }

    /// The core regression: before bounding, this observation spun at 5
    /// requests/second forever and only an external cancel could stop it.
    #[test]
    fn a_permanently_retryable_observation_stops_at_the_deadline() {
        let operations = Arc::new(RecordedStageOperations::default());
        operations.fail_observation_retryably_forever();
        let adapter = StageExecutionAdapter::new(operations.clone());
        let budget = Duration::from_millis(600);

        let started = Instant::now();
        let error = adapter
            .observe_runner_within_budget(
                &execution_request(),
                &observe_checkpoint(),
                "runner-job-1",
                &LabStagingCancellationToken::default(),
                budget,
            )
            .expect_err("a permanently failing observation must not loop forever");
        let elapsed = started.elapsed();

        // It waited out the budget rather than abandoning a transient failure
        // early, and it stopped rather than spinning.
        assert!(
            elapsed >= budget,
            "gave up after {elapsed:?}, before the {budget:?} budget"
        );
        assert!(
            elapsed < budget * 4,
            "overshot the {budget:?} budget by too much: {elapsed:?}"
        );

        // Retryable: exhausting the budget does not prove the failure is
        // permanent, so the caller's retry policy decides what happens next.
        assert_eq!(error.retryable, Some(true));
        let timeout = &error.details["lab_staging_poll_timeout"];
        assert_eq!(timeout["runner_job_id"], "runner-job-1");
        assert_eq!(
            timeout["waiting_for"],
            "a successful runner job observation"
        );
        assert_eq!(timeout["budget_ms"], 600);
        assert!(timeout["waited_ms"].as_u64().expect("waited_ms") >= 600);
        assert!(
            error.message.contains("runner-job-1"),
            "error must name what it waited on: {}",
            error.message
        );

        // Backoff, not a flat 200ms: a flat interval would have produced ~3
        // observations here, exponential backoff produces strictly fewer.
        assert!(
            operations.observation_calls() <= 4,
            "expected exponential backoff, saw {} observations",
            operations.observation_calls()
        );
    }

    /// Backoff must never be allowed to delay a cancellation response.
    #[test]
    fn observation_cancellation_is_prompt_even_under_backoff() {
        let operations = Arc::new(RecordedStageOperations::default());
        operations.fail_observation_retryably_forever();
        operations.cancel_on_observation(2);
        let adapter = StageExecutionAdapter::new(operations.clone());
        let cancellation = LabStagingCancellationToken::default();

        let started = Instant::now();
        let error = adapter
            .observe_runner_within_budget(
                &execution_request(),
                &observe_checkpoint(),
                "runner-job-1",
                &cancellation,
                // A budget far longer than the test may wait for.
                Duration::from_secs(600),
            )
            .expect_err("cancellation must surface as an error");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "cancellation took {elapsed:?}; it must be observed within a sleep slice"
        );
        assert!(
            error.message.contains("cancelled"),
            "expected a cancellation error, got: {}",
            error.message
        );
    }

    /// Bounding the loop must not start retrying failures that were always
    /// meant to be terminal.
    #[test]
    fn a_non_retryable_observation_failure_is_not_retried() {
        let operations = Arc::new(RecordedStageOperations::default());
        operations.fail_observation_non_retryably();
        let adapter = StageExecutionAdapter::new(operations.clone());

        let error = adapter
            .observe_runner_within_budget(
                &execution_request(),
                &observe_checkpoint(),
                "runner-job-1",
                &LabStagingCancellationToken::default(),
                Duration::from_secs(60),
            )
            .expect_err("a non-retryable failure must surface immediately");

        assert_eq!(operations.observation_calls(), 1);
        assert!(error
            .message
            .contains("simulated daemon observation outage"));
    }

    #[test]
    fn staging_poll_budget_follows_the_plan_deadline_with_floor_and_fallback() {
        let request = execution_request();
        assert_eq!(
            staging_poll_budget(&request),
            LAB_STAGING_POLL_FALLBACK_BUDGET,
            "a plan without a deadline uses the fallback budget"
        );

        let mut request = execution_request();
        request
            .durable_agent_task_plan
            .options
            .execution_budget
            .deadline_unix_ms = Some(now_unix_ms() + 900_000);
        let budget = staging_poll_budget(&request);
        assert!(
            budget > Duration::from_secs(870) && budget <= Duration::from_secs(900),
            "expected roughly the plan's remaining 900s, got {budget:?}"
        );

        // An expired plan deadline still buys a bounded grace to observe the
        // remote job's terminal transition instead of abandoning it instantly.
        request
            .durable_agent_task_plan
            .options
            .execution_budget
            .deadline_unix_ms = Some(now_unix_ms().saturating_sub(60_000));
        assert_eq!(staging_poll_budget(&request), LAB_STAGING_POLL_MIN_BUDGET);
    }

    #[test]
    fn staging_poll_backoff_grows_exponentially_and_caps() {
        let mut backoff = LAB_STAGING_POLL_INITIAL_BACKOFF;
        let mut seen = vec![backoff];
        for _ in 0..12 {
            backoff = next_staging_poll_backoff(backoff);
            seen.push(backoff);
        }

        assert_eq!(seen[0], Duration::from_millis(200));
        assert_eq!(seen[1], Duration::from_millis(400));
        assert_eq!(seen[2], Duration::from_millis(800));
        assert_eq!(*seen.last().expect("backoff"), LAB_STAGING_POLL_MAX_BACKOFF);
        assert!(seen
            .iter()
            .all(|step| *step <= LAB_STAGING_POLL_MAX_BACKOFF));
    }

    #[test]
    fn sleep_unless_cancelled_wakes_on_cancellation_and_otherwise_sleeps_the_interval() {
        let cancellation = LabStagingCancellationToken::default();
        cancellation.cancel();

        let started = Instant::now();
        assert!(sleep_unless_cancelled(
            Duration::from_secs(30),
            Some(&cancellation)
        ));

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "an already-cancelled token must not sleep out the interval"
        );

        let interval = Duration::from_millis(500);
        let started = Instant::now();
        assert!(!sleep_unless_cancelled(
            interval,
            Some(&LabStagingCancellationToken::default())
        ));
        assert!(
            started.elapsed() >= interval,
            "slicing the sleep must not shorten it"
        );
    }

    /// Fault injection at each receipt-committed staging boundary: a controller
    /// restart re-enters the persisted stage intent. The atomically installed
    /// receipt is the commit point, so its absence proves an unfinished stage
    /// (re-stage), a valid receipt proves completion (continue), and an invalid
    /// receipt fails closed.
    #[test]
    fn stage_intent_recovery_follows_the_atomic_completion_receipt() {
        fn persist<T: Serialize + serde::de::DeserializeOwned + Clone + PartialEq>(
            run_id: &str,
            kind: &str,
            payload: &T,
        ) {
            homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
                run_id, kind, payload,
            )
            .expect("persist stage receipt");
        }
        let stages = [
            LabStagingPhase::AcceptedMaterializeWorkspace,
            LabStagingPhase::MaterializeRuntime,
            LabStagingPhase::HydrateDependencies,
            LabStagingPhase::ObserveRunner,
        ];
        for (stage, phase) in stages.iter().enumerate() {
            for receipt in ["absent", "valid", "tampered"] {
                crate::test_support::with_isolated_home(|_| {
                    let request = execution_request();
                    let run_id = request.recipe.run_id.as_str();
                    submit_recipe_run(run_id);
                    let workspace = durable_workspace_state(&request);
                    let runtime = DurableLabRuntimeStage {
                        schema: "homeboy/durable-lab-runtime-stage/v1".to_string(),
                        run_id: run_id.to_string(),
                        runner_id: request.recipe.runner_id.clone(),
                        recipe_digest: canonical_digest(&request.recipe).expect("recipe digest"),
                        plan_digest: canonical_digest(&request.durable_agent_task_plan)
                            .expect("plan digest"),
                        workspace_id: workspace.workspace_id.clone(),
                        runtime_id: "runtime-1".to_string(),
                        output: json!({ "remote_cwd": workspace.workspace_id }),
                    };
                    let hydration_record = json!({ "NotApplied": { "reason": "fixture" } });
                    let hydration = DurableLabHydrationStage {
                        schema: "homeboy/durable-lab-hydration-stage/v1".to_string(),
                        run_id: run_id.to_string(),
                        runner_id: request.recipe.runner_id.clone(),
                        recipe_digest: canonical_digest(&request.recipe).expect("recipe digest"),
                        plan_digest: canonical_digest(&request.durable_agent_task_plan)
                            .expect("plan digest"),
                        workspace_id: workspace.workspace_id.clone(),
                        runtime_id: runtime.runtime_id.clone(),
                        hydration_id: canonical_digest(&hydration_record)
                            .expect("hydration digest"),
                        plan: Value::Null,
                        hydration_record: hydration_record.clone(),
                        hydration_metadata: hydration_metadata_from_record(&hydration_record),
                        execution_ids: Vec::new(),
                        dispatch_inputs: json!({
                            "workspace_stage": workspace.stage,
                            "runtime_output": runtime.output,
                            "plan": null,
                        }),
                    };
                    let terminal = DurableLabTerminalReceipt {
                        schema: "homeboy/durable-lab-terminal-receipt/v1".to_string(),
                        run_id: run_id.to_string(),
                        runner_id: request.recipe.runner_id.clone(),
                        runner_job_id: "runner-job-1".to_string(),
                        status: "succeeded".to_string(),
                    };
                    let persist_receipt = |index: usize, tampered: bool| match index {
                        0 => {
                            let mut receipt = workspace.clone();
                            if tampered {
                                receipt.stage["source_snapshot"]["remote_path"] = json!("/other");
                            }
                            persist(
                                run_id,
                                DURABLE_LAB_WORKSPACE_STAGE_ATTACHMENT_KIND,
                                &receipt,
                            );
                        }
                        1 => {
                            let mut receipt = runtime.clone();
                            if tampered {
                                receipt.output["remote_cwd"] = json!("/other");
                            }
                            persist(run_id, DURABLE_LAB_RUNTIME_STAGE_ATTACHMENT_KIND, &receipt);
                        }
                        2 => {
                            let mut receipt = hydration.clone();
                            if tampered {
                                receipt.hydration_id = "sha256:other".to_string();
                            }
                            persist(
                                run_id,
                                DURABLE_LAB_HYDRATION_STAGE_ATTACHMENT_KIND,
                                &receipt,
                            );
                        }
                        _ => {
                            let mut receipt = terminal.clone();
                            if tampered {
                                receipt.runner_job_id = "runner-job-other".to_string();
                            }
                            persist(
                                run_id,
                                DURABLE_LAB_TERMINAL_RECEIPT_ATTACHMENT_KIND,
                                &receipt,
                            );
                        }
                    };
                    let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
                    if stage >= 1 {
                        checkpoint.source_snapshot_id = Some(workspace.source_snapshot_id.clone());
                        checkpoint.workspace_id = Some(workspace.workspace_id.clone());
                    }
                    if stage >= 2 {
                        checkpoint.runtime_id = Some(runtime.runtime_id.clone());
                    }
                    if stage >= 3 {
                        checkpoint.hydration_id = Some(hydration.hydration_id.clone());
                        checkpoint.final_runner_job_id = Some(terminal.runner_job_id.clone());
                    }
                    checkpoint.phase = phase.clone();
                    let intent = checkpoint.intent_for_current_action();
                    checkpoint.stage_intent = Some(intent.clone());
                    for completed in 0..stage {
                        persist_receipt(completed, false);
                    }
                    if receipt != "absent" {
                        persist_receipt(stage, receipt == "tampered");
                    }

                    let recovered = ProductionLabStagingOperations.recover_stage(
                        &request,
                        &checkpoint,
                        &intent,
                    );
                    let case = format!("{phase:?} with {receipt} receipt");
                    match receipt {
                        "absent" => assert!(
                            recovered
                                .unwrap_or_else(|error| panic!("{case} must re-stage: {error}"))
                                .is_none(),
                            "{case} must re-stage the unfinished operation"
                        ),
                        "valid" => {
                            let effect = recovered
                                .unwrap_or_else(|error| panic!("{case} must continue: {error}"))
                                .unwrap_or_else(|| panic!("{case} must continue from its receipt"));
                            assert!(
                                matches!(
                                    (stage, &effect),
                                    (0, LabStagingStageEffect::Workspace(_, _))
                                        | (1, LabStagingStageEffect::Runtime(_))
                                        | (2, LabStagingStageEffect::Hydration(_))
                                        | (3, LabStagingStageEffect::Observe)
                                ),
                                "{case} recovered {effect:?}"
                            );
                        }
                        _ => assert_eq!(
                            recovered
                                .expect_err(&format!("{case} must fail closed"))
                                .code,
                            homeboy_core::ErrorCode::ValidationInvalidArgument,
                            "{case}"
                        ),
                    }
                });
            }
        }
    }

    struct CancellationAdapter(Arc<AtomicUsize>);

    impl LabStagingExecutionAdapter for CancellationAdapter {
        fn execute(
            &self,
            _request: &LabStagingExecutionRequest,
            checkpoint: LabStagingCheckpoint,
            _cancellation: LabStagingCancellationToken,
            _job: ControllerJobHandle,
        ) -> Result<LabStagingCheckpoint> {
            Ok(checkpoint)
        }

        fn cancel(
            &self,
            _request: &LabStagingExecutionRequest,
            checkpoint: &LabStagingCheckpoint,
        ) -> Result<()> {
            assert_eq!(
                checkpoint.final_runner_job_id.as_deref(),
                Some("runner-job-1")
            );
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct HarnessAdapter {
        executes: Arc<AtomicUsize>,
        resumes: Arc<AtomicUsize>,
    }

    impl HarnessAdapter {
        fn complete(
            mut checkpoint: LabStagingCheckpoint,
            job: ControllerJobHandle,
        ) -> Result<LabStagingCheckpoint> {
            checkpoint.phase = LabStagingPhase::Completed;
            checkpoint.source_snapshot_id = Some("snapshot-harness".to_string());
            checkpoint.workspace_id = Some("workspace-harness".to_string());
            checkpoint.runtime_id = Some("runtime-harness".to_string());
            checkpoint.hydration_id = Some("hydration-harness".to_string());
            checkpoint.final_runner_job_id = Some("runner-job-harness".to_string());
            job.progress(serde_json::to_value(&checkpoint).map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("serialize harness progress".to_string()),
                )
            })?)?;
            Ok(checkpoint)
        }
    }

    impl LabStagingExecutionAdapter for HarnessAdapter {
        fn execute(
            &self,
            _request: &LabStagingExecutionRequest,
            checkpoint: LabStagingCheckpoint,
            _cancellation: LabStagingCancellationToken,
            job: ControllerJobHandle,
        ) -> Result<LabStagingCheckpoint> {
            self.executes.fetch_add(1, Ordering::SeqCst);
            Self::complete(checkpoint, job)
        }

        fn resume(
            &self,
            _request: &LabStagingExecutionRequest,
            checkpoint: LabStagingCheckpoint,
            _cancellation: LabStagingCancellationToken,
            job: ControllerJobHandle,
        ) -> Result<LabStagingCheckpoint> {
            self.resumes.fetch_add(1, Ordering::SeqCst);
            Self::complete(checkpoint, job)
        }

        fn cancel(
            &self,
            _request: &LabStagingExecutionRequest,
            _checkpoint: &LabStagingCheckpoint,
        ) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn lab_staging_startup_recovers_dead_lease_dispatch_and_cancellation() {
        crate::test_support::with_isolated_home(|root| {
            clear_installed_adapter();
            register();
            // The transport fixture reports the recorded runner as terminal;
            // use the production phase machine and driver, not a resume stub.
            let operations = Arc::new(RecordedStageOperations::default());
            install_production_execution_adapter(Arc::new(StageExecutionAdapter::new(
                operations.clone(),
            )));
            for cancelled in [false, true] {
                let run_id = if cancelled {
                    "restart-cancel"
                } else {
                    "restart-result"
                };
                submit_recipe_run(run_id);
                persist_lab_staging_recipe(
                    run_id,
                    "lab-1",
                    &recipe_request(
                        Some(recipe_command()),
                        &["agent-task".into(), "run-plan".into()],
                        HashMap::new(),
                    ),
                )
                .expect("recipe");
                let attachment =
                    homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
                        LabStagingRecipe,
                    >(run_id, LAB_STAGING_RECIPE_ATTACHMENT_KIND)
                    .expect("attachment");
                let plan = homeboy_agents::agent_task_lifecycle::load_controller_plan(run_id)
                    .expect("plan");
                let envelope = LabStagingDispatchEnvelope::new(
                    run_id,
                    "lab-1",
                    LabStagingInputRef::AgentTaskAttempt {
                        run_id: run_id.into(),
                        recipe: LabStagingRecipeRef::from_authority(
                            attachment.payload_digest,
                            &plan,
                        )
                        .expect("reference"),
                    },
                );
                let path = root.path().join(format!("{run_id}.sqlite"));
                let harness = ControllerJobHarness::durable(
                    Arc::new(LabStagingDispatchDriver),
                    serde_json::to_value(&envelope).unwrap(),
                    &path,
                    "dead-lease",
                )
                .unwrap();
                if cancelled {
                    // No prepare/checkpoint and no runner admission survived.
                    harness
                        .request_cancellation("cancel before dispatch")
                        .unwrap();
                } else {
                    let mut checkpoint = LabStagingCheckpoint::initial(&envelope);
                    checkpoint.phase = LabStagingPhase::ObserveRunner;
                    checkpoint.source_snapshot_id = Some("snapshot-harness".into());
                    checkpoint.workspace_id = Some("workspace-harness".into());
                    checkpoint.runtime_id = Some("runtime-harness".into());
                    checkpoint.hydration_id = Some("hydration-harness".into());
                    checkpoint.final_runner_job_id = Some("runner-job-1".into());
                    harness
                        .handle()
                        .checkpoint(serde_json::to_value(checkpoint).unwrap())
                        .unwrap();
                }
                let restarted = harness.reopen(&path, "replacement-lease").unwrap();
                restarted.recover_after_restart();
                let terminal = restarted
                    .wait_until_terminal()
                    .expect("startup must settle stranded dispatch");
                assert_eq!(
                    terminal.status,
                    if cancelled {
                        homeboy_core::api_jobs::JobStatus::Cancelled
                    } else {
                        homeboy_core::api_jobs::JobStatus::Succeeded
                    }
                );
            }
            assert_eq!(operations.observation_calls.load(Ordering::SeqCst), 1);
            assert!(!operations.calls().contains(&"dispatch"));
            assert!(operations.calls().contains(&"prove-no-admission"));
            clear_installed_adapter();
        });
    }

    #[test]
    fn execute_and_resume_use_the_controller_job_handle_boundary() {
        crate::test_support::with_isolated_home(|_| {
            clear_installed_adapter();
            let run_id = "lab-controller-harness";
            submit_recipe_run(run_id);
            let args = vec!["agent-task".to_string(), "run-plan".to_string()];
            persist_lab_staging_recipe(
                run_id,
                "lab-1",
                &recipe_request(Some(recipe_command()), &args, HashMap::new()),
            )
            .expect("persist recipe");
            let attachment = homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
                LabStagingRecipe,
            >(run_id, LAB_STAGING_RECIPE_ATTACHMENT_KIND)
            .expect("recipe attachment");
            let plan = homeboy_agents::agent_task_lifecycle::load_controller_plan(run_id)
                .expect("durable plan");
            let envelope = LabStagingDispatchEnvelope::new(
                run_id,
                "lab-1",
                LabStagingInputRef::AgentTaskAttempt {
                    run_id: run_id.to_string(),
                    recipe: LabStagingRecipeRef::from_authority(attachment.payload_digest, &plan)
                        .expect("recipe reference"),
                },
            );
            let request = serde_json::to_value(envelope).expect("serialize envelope");
            let driver: Arc<dyn ControllerJobDriver> = Arc::new(LabStagingDispatchDriver);
            let harness = ControllerJobHarness::new(Arc::clone(&driver), request.clone())
                .expect("construct controller job harness");
            let prepared = driver.prepare(request).expect("prepare Lab staging");
            let executes = Arc::new(AtomicUsize::new(0));
            let resumes = Arc::new(AtomicUsize::new(0));
            install_production_execution_adapter(Arc::new(HarnessAdapter {
                executes: Arc::clone(&executes),
                resumes: Arc::clone(&resumes),
            }));

            let result = driver
                .execute(prepared, harness.handle())
                .expect("execute Lab staging through harness");
            assert_eq!(result["phase"], "completed");
            assert_eq!(executes.load(Ordering::SeqCst), 1);
            assert!(
                !cancellations().lock().expect("lock").contains_key(run_id),
                "a finished execution leaves no cancellation token behind"
            );
            let checkpoint = harness
                .checkpoint()
                .expect("read checkpoint")
                .expect("completed checkpoint");
            assert_eq!(checkpoint["final_runner_job_id"], "runner-job-harness");
            let progress = harness
                .events()
                .expect("read controller events")
                .into_iter()
                .find(|event| event.kind == JobEventKind::Progress)
                .and_then(|event| event.data)
                .expect("projected staging progress");
            assert_eq!(progress["phase"], "completed");
            assert!(progress.get("input").is_none());

            let resumed = driver
                .resume(result, harness.handle())
                .expect("resume Lab staging through harness");
            assert_eq!(resumed["phase"], "completed");
            assert_eq!(resumes.load(Ordering::SeqCst), 1);
            clear_installed_adapter();
        });
    }

    #[test]
    fn cancellation_signals_the_owned_token_before_adapter_confirmation() {
        crate::test_support::with_isolated_home(|_| {
            let run_id = "cancel-authority";
            submit_recipe_run(run_id);
            let args = vec!["agent-task".to_string(), "run-plan".to_string()];
            persist_lab_staging_recipe(
                run_id,
                "lab-1",
                &recipe_request(Some(recipe_command()), &args, HashMap::new()),
            )
            .expect("persist");
            let attachment = homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
                LabStagingRecipe,
            >(run_id, LAB_STAGING_RECIPE_ATTACHMENT_KIND)
            .expect("attachment");
            let plan =
                homeboy_agents::agent_task_lifecycle::load_controller_plan(run_id).expect("plan");
            let envelope = LabStagingDispatchEnvelope::new(
                run_id,
                "lab-1",
                LabStagingInputRef::AgentTaskAttempt {
                    run_id: run_id.to_string(),
                    recipe: LabStagingRecipeRef::from_authority(attachment.payload_digest, &plan)
                        .expect("ref"),
                },
            );
            let mut checkpoint = LabStagingCheckpoint::initial(&envelope);
            checkpoint.phase = LabStagingPhase::Completed;
            checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
            checkpoint.workspace_id = Some("workspace-1".to_string());
            checkpoint.runtime_id = Some("runtime-1".to_string());
            checkpoint.hydration_id = Some("hydration-1".to_string());
            checkpoint.final_runner_job_id = Some("runner-job-1".to_string());
            cancellations()
                .lock()
                .expect("lock")
                .remove(&checkpoint.run_id);
            let cancelled = Arc::new(AtomicUsize::new(0));
            install_production_execution_adapter(Arc::new(CancellationAdapter(Arc::clone(
                &cancelled,
            ))));

            LabStagingDispatchDriver
                .cancel(&serde_json::to_value(&checkpoint).expect("serialize"))
                .expect("cancel");

            assert!(cancellations()
                .lock()
                .expect("lock")
                .get(&checkpoint.run_id)
                .expect("recreated cancellation token")
                .is_cancelled());
            assert_eq!(cancelled.load(Ordering::SeqCst), 1);
            clear_installed_adapter();
            cancellations()
                .lock()
                .expect("lock")
                .remove(&checkpoint.run_id);
        });
    }

    #[test]
    fn malformed_or_inconsistent_checkpoint_is_rejected_before_projection() {
        // A raw locator is never an accepted staging input reference.
        assert!(LabStagingDispatchDriver::envelope(&json!({
            "schema": LAB_STAGING_DISPATCH_SCHEMA,
            "run_id": "attempt-1",
            "runner_id": "lab-1",
            "input": { "type": "uri", "locator": "file:///private/input.json" },
        }))
        .is_err());

        let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
        checkpoint.phase = LabStagingPhase::Completed;
        checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
        checkpoint.workspace_id = Some("workspace-1".to_string());
        checkpoint.runtime_id = Some("runtime-1".to_string());
        // A dispatching phase cannot omit completed hydration/final handoff.
        assert!(LabStagingDispatchDriver::checkpoint(
            serde_json::to_value(&checkpoint).expect("serialize"),
        )
        .is_err());

        checkpoint.phase = LabStagingPhase::AcceptedMaterializeWorkspace;
        checkpoint.workspace_id = Some("workspace-1".to_string());
        assert!(LabStagingDispatchDriver::checkpoint(
            serde_json::to_value(&checkpoint).expect("serialize"),
        )
        .is_err());

        let mut inconsistent = LabStagingCheckpoint::initial(&envelope());
        inconsistent.input = LabStagingInputRef::AgentTaskAttempt {
            run_id: "another-attempt".to_string(),
            recipe: recipe_ref(),
        };
        assert!(LabStagingDispatchDriver::checkpoint(
            serde_json::to_value(&inconsistent).expect("serialize"),
        )
        .is_err());
    }

    fn record_workspace_stage_copy(
        run_id: &str,
        change_after_sealing: bool,
    ) -> (
        Result<(String, String)>,
        homeboy_engine_primitives::phase_timing::PhaseTimingReport,
    ) {
        use homeboy_core::test_support::run_git_fixture_command as git;
        let mut recorded = None;
        homeboy_core::test_support::with_isolated_home(|home| {
            let source = home.path().join("source");
            std::fs::create_dir(&source).unwrap();
            std::fs::write(source.join("input.txt"), "source").unwrap();
            git(&source, &["init", "-q"]);
            git(&source, &["add", "."]);
            git(
                &source,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-qm",
                    "source",
                ],
            );
            let runner_root = home.path().join("runner-workspaces");
            std::fs::create_dir(&runner_root).unwrap();
            crate::create(
                &json!({"id":"lab-1", "kind":"local", "workspace_root":runner_root}).to_string(),
                false,
            )
            .unwrap();
            let identity =
                crate::generic_lab_replay_artifact_identity_for_runner("lab-1", &source).unwrap();
            let args = ["homeboy", "review", "lint"].map(str::to_string);
            let command = homeboy_core::lab_routing::lab_offload_command_from_contract(
                homeboy_core::lab_contract::LabCommandContract::portable(
                    "review lint",
                    None,
                    false,
                    &[],
                ),
                Vec::new(),
            );
            submit_recipe_run(run_id);
            let request = LabOffloadRequest {
                source_path: Some(&source),
                expected_source_snapshot_identity: change_after_sealing
                    .then_some(identity.as_str()),
                require_controller_git_bundle: false,
                job_overrides: Default::default(),
                ..recipe_request(Some(command), &args, HashMap::new())
            };
            persist_lab_staging_recipe(run_id, "lab-1", &request).unwrap();
            let request =
                LabStagingExecutionRequest::from(load_lab_staging_recipe(run_id).unwrap());
            if change_after_sealing {
                std::fs::write(source.join("input.txt"), "different source").unwrap();
            }
            let store = homeboy_core::observation::ObservationStore::open_initialized().unwrap();
            let lifecycle =
                homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .unwrap();
            let _timing = homeboy_core::observation::phase_context::enter(Some((
                lifecycle.observation_db_path(),
                run_id.to_string(),
            )));
            let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
            checkpoint.run_id = run_id.to_string();
            checkpoint.phase = LabStagingPhase::AcceptedMaterializeWorkspace;
            checkpoint.start_phase_timing();
            let result = ProductionLabStagingOperations.materialize_workspace(
                &request,
                &checkpoint,
                None,
                &LabStagingCancellationToken::default(),
            );
            checkpoint.finish_phase_timing(if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            });
            if let Ok((_, workspace)) = &result {
                assert_eq!(
                    std::fs::read_to_string(Path::new(workspace).join("input.txt")).unwrap(),
                    "source"
                );
            }
            recorded = Some((result, store.phase_spans(run_id).unwrap()));
        });
        recorded.unwrap()
    }

    fn assert_workspace_stage_spans(
        report: &homeboy_engine_primitives::phase_timing::PhaseTimingReport,
        parts: &[&str],
        failed_part: Option<&str>,
    ) {
        use homeboy_engine_primitives::phase_timing::PhaseStatus;
        let stage = report
            .spans
            .iter()
            .find(|span| span.id == "stage.lab.workspace")
            .unwrap();
        let start = |timestamp: &str| {
            chrono::DateTime::parse_from_rfc3339(timestamp)
                .unwrap()
                .timestamp_millis() as f64
        };
        assert_eq!(
            stage.status,
            if failed_part.is_some() {
                PhaseStatus::Failed
            } else {
                PhaseStatus::Ok
            }
        );
        for part in parts {
            let id = format!("stage.lab.source_materialization.{part}");
            let span = report
                .spans
                .iter()
                .find(|span| span.id == id)
                .unwrap_or_else(|| panic!("missing {id}: {:?}", report.spans));
            assert_eq!(
                span.status,
                if failed_part == Some(*part) {
                    PhaseStatus::Failed
                } else {
                    PhaseStatus::Ok
                },
                "{id}"
            );
            let offset = start(&span.started_at) - start(&stage.started_at);
            assert!(
                offset >= 0.0
                    && offset + span.duration_ms.unwrap() <= stage.duration_ms.unwrap() + 1.0,
                "{id} escaped stage.lab.workspace"
            );
        }
    }

    #[test]
    fn workspace_stage_spans_cover_the_source_copy() {
        if crate::test_support::isolated_process() {
            return;
        }
        let (result, report) = record_workspace_stage_copy("workspace-spans-success", false);
        result.unwrap();
        assert_workspace_stage_spans(
            &report,
            &[
                "attachment_check",
                "changed_since_preflight",
                "provider_preflight",
                "gate_inputs",
                "secret_preflight",
                "path_planning",
                "cook_workspace_attestation",
                "replay_seal",
                "evidence_inputs",
                "workspace_batch",
                "transfer_setup",
                "validation_dependencies",
                "snapshot_policy",
                "content_manifest_hash",
                "snapshot_summary",
                "checkout_provenance",
                "plan",
                "storage_admission",
                "git_install_preflight",
                "bundle_object_closure",
                "bundle_build",
                "bundle_hash",
                "bundle_metadata",
                "commit_manifest",
                "commit",
                "transfer_cleanup",
                "source_snapshot",
                "at_files",
                "evidence_transfer",
                "runtime_overlays",
                "rig_components",
                "broker_targets",
                "argument_remapping",
                "runner_command_plan",
                "durable_attachment",
            ],
            None,
        );
    }

    #[test]
    fn workspace_stage_spans_survive_a_failed_source_copy() {
        if crate::test_support::isolated_process() {
            return;
        }
        let (result, report) = record_workspace_stage_copy("workspace-spans-failure", true);
        let error = result.unwrap_err();
        assert!(
            error.message.contains("immutable replay identity"),
            "{error:?}"
        );
        assert_workspace_stage_spans(
            &report,
            &[
                "attachment_check",
                "path_planning",
                "cook_workspace_attestation",
                "replay_seal",
            ],
            Some("replay_seal"),
        );
        assert!(!report
            .spans
            .iter()
            .any(|span| span.id == "stage.lab.source_materialization.durable_attachment"));
    }

    #[test]
    fn durable_review_stages_repository_and_runs_in_subdirectory() {
        use homeboy_core::test_support::run_git_fixture_command as git;

        for (verb, explicit_path) in [
            ("lint", false),
            ("lint", true),
            ("test", false),
            ("test", true),
        ] {
            crate::test_support::with_isolated_home(|home| {
                let root = home.path().join("monorepo");
                let scope = Path::new("projects/plugins/example");
                let component = root.join(scope);
                let sibling = root.join("projects/packages/autoloader");
                for directory in [&component, &sibling] {
                    std::fs::create_dir_all(directory).unwrap();
                    std::fs::write(directory.join("composer.json"), "{}").unwrap();
                }
                std::fs::write(component.join("homeboy.json"), r#"{"id":"example"}"#).unwrap();
                git(&root, &["init", "-q"]);
                git(&root, &["add", "."]);
                git(
                    &root,
                    &[
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.com",
                        "commit",
                        "-qm",
                        "fixture",
                    ],
                );

                let remote = home.path().join("runner-workspaces");
                std::fs::create_dir(&remote).unwrap();
                crate::create(
                    &json!({"id": "lab-1", "kind": "local", "workspace_root": remote}).to_string(),
                    false,
                )
                .unwrap();
                let mut args = ["homeboy", "review", verb].map(str::to_string).to_vec();
                if explicit_path {
                    args.extend(["--path".to_string(), ".".to_string()]);
                } else {
                    args.push("example".to_string());
                }
                let label = if verb == "lint" {
                    "review lint"
                } else {
                    "review test"
                };
                let command = homeboy_core::lab_routing::lab_offload_command_from_contract(
                    homeboy_core::lab_contract::LabCommandContract::portable(
                        label,
                        None,
                        false,
                        &[],
                    ),
                    Vec::new(),
                );
                let run_id = "durable-scoped-review";
                submit_recipe_run(run_id);
                let identity =
                    crate::generic_lab_replay_artifact_identity_for_runner("lab-1", &root)
                        .expect("attest the repository, not the review subdirectory");
                let request = LabOffloadRequest {
                    source_path: Some(&component),
                    expected_source_snapshot_identity: Some(&identity),
                    require_controller_git_bundle: false,
                    job_overrides: Default::default(),
                    ..recipe_request(Some(command), &args, HashMap::new())
                };
                persist_lab_staging_recipe(run_id, "lab-1", &request).unwrap();
                let request =
                    LabStagingExecutionRequest::from(load_lab_staging_recipe(run_id).unwrap());
                assert_eq!(
                    request.recipe.source_path.as_deref(),
                    Some(root.canonicalize().unwrap().as_path())
                );
                assert_eq!(request.recipe.review_subdirectory.as_deref(), Some(scope));
                let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
                checkpoint.phase = LabStagingPhase::AcceptedMaterializeWorkspace;
                let (snapshot, workspace) = ProductionLabStagingOperations
                    .materialize_workspace(
                        &request,
                        &checkpoint,
                        None,
                        &LabStagingCancellationToken::default(),
                    )
                    .expect("durable controller workspace materialization");
                checkpoint.phase = LabStagingPhase::MaterializeRuntime;
                checkpoint.source_snapshot_id = Some(snapshot);
                checkpoint.workspace_id = Some(workspace);
                let workspace =
                    ProductionLabStagingOperations::durable_workspace(&request).unwrap();
                workspace.payload.validate(&request, &checkpoint).unwrap();
                let cwd = workspace.payload.command_cwd().unwrap();
                let staged_root = Path::new(&workspace.payload.remote_cwd);
                assert!(staged_root
                    .join("projects/packages/autoloader/composer.json")
                    .is_file());
                assert_eq!(Path::new(&cwd), staged_root.join(scope));
                let command: Vec<String> =
                    serde_json::from_value(workspace.payload.stage["command"].clone()).unwrap();
                let path = command.windows(2).find(|args| args[0] == "--path");
                assert_eq!(
                    path.map(|pair| pair[1].as_str()),
                    explicit_path.then_some(cwd.as_str())
                );
                assert!(Path::new(&cwd).join("homeboy.json").is_file());
                let source: homeboy_core::source_snapshot::SourceSnapshot =
                    serde_json::from_value(workspace.payload.stage["source_snapshot"].clone())
                        .unwrap();
                assert_eq!(
                    source.local_path.as_deref(),
                    root.canonicalize().unwrap().to_str()
                );
                assert_eq!(source.remote_path.as_deref(), staged_root.to_str());
            });
        }
    }

    fn durable_workspace_state(request: &LabStagingExecutionRequest) -> DurableLabWorkspaceStage {
        DurableLabWorkspaceStage {
            schema: "homeboy/durable-lab-workspace-stage/v1".to_string(),
            run_id: request.recipe.run_id.clone(),
            runner_id: request.recipe.runner_id.clone(),
            recipe_digest: canonical_digest(&request.recipe).expect("recipe digest"),
            plan_digest: canonical_digest(&request.durable_agent_task_plan).expect("plan digest"),
            source_snapshot_id: "snapshot-1".to_string(),
            workspace_id: "/runner/workspaces/attempt-1".to_string(),
            remote_cwd: "/runner/workspaces/attempt-1".to_string(),
            homeboy_handoff_identity: None,
            stage: json!({
                "remote_cwd": "/runner/workspaces/attempt-1",
                "source_snapshot": {
                    "workspace_snapshot_identity": "snapshot-1",
                    "remote_path": "/runner/workspaces/attempt-1",
                },
                "command": ["homeboy", "agent-task", "run-plan"],
                "remapped_args": ["agent-task", "run-plan"],
            }),
        }
    }

    #[test]
    fn durable_workspace_state_reuses_exact_recording_and_fails_closed_on_tamper_or_recipe_change()
    {
        let request = execution_request();
        let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
        checkpoint.phase = LabStagingPhase::MaterializeRuntime;
        checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
        checkpoint.workspace_id = Some("/runner/workspaces/attempt-1".to_string());
        let durable = durable_workspace_state(&request);

        durable
            .validate(&request, &checkpoint)
            .expect("valid resume");

        let mut tampered = durable.clone();
        tampered.stage["source_snapshot"]["remote_path"] = json!("/other");
        assert!(tampered.validate(&request, &checkpoint).is_err());

        let mut changed = request.clone();
        changed.recipe.normalized_args.push("--changed".to_string());
        assert!(durable.validate(&changed, &checkpoint).is_err());
    }

    #[test]
    fn durable_hydration_receipt_binds_results_and_dispatch_inputs() {
        let request = execution_request();
        let workspace = durable_workspace_state(&request);
        let plan = serde_json::to_value(homeboy_core::plan::HomeboyPlan::for_description(
            homeboy_core::plan::PlanKind::LabOffload,
            "hydration",
        ))
        .expect("plan");
        let runtime = DurableLabRuntimeStage {
            schema: "homeboy/durable-lab-runtime-stage/v1".to_string(),
            run_id: request.recipe.run_id.clone(),
            runner_id: request.recipe.runner_id.clone(),
            recipe_digest: canonical_digest(&request.recipe).expect("recipe digest"),
            plan_digest: canonical_digest(&request.durable_agent_task_plan).expect("plan digest"),
            workspace_id: workspace.workspace_id.clone(),
            runtime_id: "runtime-1".to_string(),
            output: json!({ "remote_cwd": workspace.workspace_id, "plan": plan }),
        };
        // A warm runner reports its prepared cache instead of installing.
        for (status, cache_source, execution_ids) in [
            ("hydrated", None, vec!["hydration-job-1".to_string()]),
            (
                crate::lab::offload::REUSED_PREPARED_CACHE,
                Some("runner_prepared_source"),
                Vec::new(),
            ),
            (
                crate::lab::offload::RESTORED_CONTROLLER_CACHE,
                Some("controller_package"),
                Vec::new(),
            ),
        ] {
            let mut applied = json!({
                "schema": crate::lab::offload::HYDRATION_SCHEMA,
                "status": status,
                "workspace": workspace.workspace_id,
                "steps": execution_ids
                    .iter()
                    .map(|job_id| json!({ "job_id": job_id }))
                    .collect::<Vec<_>>(),
            });
            if let Some(cache_source) = cache_source {
                applied["cache_source"] = json!(cache_source);
            }
            let hydration_record = json!({ "Applied": applied });
            let hydration_id = canonical_digest(&hydration_record).expect("hydration digest");
            let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
            checkpoint.phase = LabStagingPhase::DispatchRunner;
            checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
            checkpoint.workspace_id = Some(workspace.workspace_id.clone());
            checkpoint.runtime_id = Some("runtime-1".to_string());
            checkpoint.hydration_id = Some(hydration_id.clone());
            let receipt = DurableLabHydrationStage {
                schema: "homeboy/durable-lab-hydration-stage/v1".to_string(),
                run_id: request.recipe.run_id.clone(),
                runner_id: request.recipe.runner_id.clone(),
                recipe_digest: runtime.recipe_digest.clone(),
                plan_digest: runtime.plan_digest.clone(),
                workspace_id: workspace.workspace_id.clone(),
                runtime_id: runtime.runtime_id.clone(),
                hydration_id,
                plan: runtime.output["plan"].clone(),
                hydration_metadata: hydration_metadata_from_record(&hydration_record),
                hydration_record,
                execution_ids,
                dispatch_inputs: json!({
                    "workspace_stage": workspace.stage,
                    "runtime_output": runtime.output,
                    "plan": runtime.output["plan"],
                }),
            };
            receipt
                .validate(&request, &checkpoint, &workspace, &runtime)
                .unwrap_or_else(|error| panic!("{status} receipt must bind: {error}"));

            let mut tampered = receipt.clone();
            tampered.execution_ids.push("unrecorded-job".to_string());
            assert!(
                tampered
                    .validate(&request, &checkpoint, &workspace, &runtime)
                    .is_err(),
                "{status}: execution IDs must match the record"
            );
            let mut different_runner = request.clone();
            different_runner.recipe.runner_id = "other-runner".to_string();
            assert!(
                receipt
                    .validate(&different_runner, &checkpoint, &workspace, &runtime)
                    .is_err(),
                "{status}: the receipt is bound to its runner"
            );
        }
    }

    #[test]
    fn dispatch_receipt_fails_closed_on_tamper() {
        let request = execution_request();
        let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
        checkpoint.phase = LabStagingPhase::ObserveRunner;
        checkpoint.source_snapshot_id = Some("snapshot-1".to_string());
        checkpoint.workspace_id = Some("workspace-1".to_string());
        checkpoint.runtime_id = Some("runtime-1".to_string());
        checkpoint.hydration_id = Some("hydration-1".to_string());
        checkpoint.final_runner_job_id = Some("runner-job-1".to_string());
        let receipt = DurableLabDispatchReceipt {
            schema: "homeboy/durable-lab-dispatch-receipt/v1".to_string(),
            run_id: request.recipe.run_id.clone(),
            runner_id: request.recipe.runner_id.clone(),
            recipe_digest: canonical_digest(&request.recipe).expect("digest"),
            workspace_attachment_digest: "sha256:workspace".to_string(),
            runtime_attachment_digest: "sha256:runtime".to_string(),
            hydration_attachment_digest: "sha256:hydration".to_string(),
            daemon_lease_id: Some("lease-1".to_string()),
            reservation_job_id: Some("reservation-1".to_string()),
            runner_job_id: "runner-job-1".to_string(),
            remote_workspace: "/runner/workspace".to_string(),
            remote_command: vec!["homeboy".to_string(), "agent-task".to_string()],
            workload_identity: "sha256:workload".to_string(),
            homeboy_handoff_execution_evidence: None,
        };
        receipt.validate(&request, &checkpoint).expect("receipt");
        let mut tampered = receipt;
        tampered.runner_job_id = "other-job".to_string();
        assert!(tampered.validate(&request, &checkpoint).is_err());
    }

    #[test]
    fn production_dispatch_recovery_rebuilds_receipt_after_accepted_bind_before_receipt() {
        crate::test_support::with_isolated_home(|_| {
            let request = execution_request();
            submit_recipe_run(&request.recipe.run_id);
            homeboy_agents::agent_task_lifecycle::record_lab_offload_phase(
                &request.recipe.run_id,
                &request.recipe.runner_id,
                "dispatching",
                Some("/runner/workspaces/attempt-1"),
                None,
                Some(&request.durable_agent_task_plan),
            )
            .expect("record staging handoff");

            let workspace = durable_workspace_state(&request);
            let mut checkpoint = LabStagingCheckpoint::initial(&envelope());
            checkpoint.phase = LabStagingPhase::DispatchRunner;
            checkpoint.source_snapshot_id = Some(workspace.source_snapshot_id.clone());
            checkpoint.workspace_id = Some(workspace.workspace_id.clone());
            checkpoint.runtime_id = Some("runtime-1".to_string());

            let runtime = DurableLabRuntimeStage {
                schema: "homeboy/durable-lab-runtime-stage/v1".to_string(),
                run_id: request.recipe.run_id.clone(),
                runner_id: request.recipe.runner_id.clone(),
                recipe_digest: canonical_digest(&request.recipe).expect("recipe digest"),
                plan_digest: canonical_digest(&request.durable_agent_task_plan)
                    .expect("plan digest"),
                workspace_id: workspace.workspace_id.clone(),
                runtime_id: "runtime-1".to_string(),
                output: json!({
                    "remote_cwd": workspace.workspace_id,
                    "command": ["homeboy", "agent-task", "run-plan"],
                }),
            };
            let hydration_record = json!({ "NotApplied": { "reason": "fixture" } });
            let hydration = DurableLabHydrationStage {
                schema: "homeboy/durable-lab-hydration-stage/v1".to_string(),
                run_id: request.recipe.run_id.clone(),
                runner_id: request.recipe.runner_id.clone(),
                recipe_digest: canonical_digest(&request.recipe).expect("recipe digest"),
                plan_digest: canonical_digest(&request.durable_agent_task_plan)
                    .expect("plan digest"),
                workspace_id: workspace.workspace_id.clone(),
                runtime_id: runtime.runtime_id.clone(),
                hydration_id: canonical_digest(&hydration_record).expect("hydration digest"),
                plan: Value::Null,
                hydration_record: hydration_record.clone(),
                hydration_metadata: hydration_metadata_from_record(&hydration_record),
                execution_ids: Vec::new(),
                dispatch_inputs: json!({
                    "workspace_stage": workspace.stage,
                    "runtime_output": runtime.output,
                    "plan": null,
                }),
            };
            checkpoint.hydration_id = Some(hydration.hydration_id.clone());
            homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
                &request.recipe.run_id,
                DURABLE_LAB_WORKSPACE_STAGE_ATTACHMENT_KIND,
                &workspace,
            )
            .expect("persist workspace receipt");
            homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
                &request.recipe.run_id,
                DURABLE_LAB_RUNTIME_STAGE_ATTACHMENT_KIND,
                &runtime,
            )
            .expect("persist runtime receipt");
            homeboy_agents::agent_task_lifecycle::persist_private_run_attachment(
                &request.recipe.run_id,
                DURABLE_LAB_HYDRATION_STAGE_ATTACHMENT_KIND,
                &hydration,
            )
            .expect("persist hydration receipt");

            // Before any runner job is bound, the unreceipted intent
            // re-stages the dispatch instead of failing closed (#17830).
            let intent = checkpoint.intent_for_current_action();
            assert!(ProductionLabStagingOperations
                .recover_stage(&request, &checkpoint, &intent)
                .expect("an unbound dispatch intent re-stages")
                .is_none());

            homeboy_agents::agent_task_lifecycle::bind_accepted_lab_runner_job(
                &homeboy_core::lab_contract::RunnerJobIdentity::new(
                    &request.recipe.run_id,
                    &request.recipe.runner_id,
                    "runner-job-accepted",
                ),
                "/runner/workspaces/attempt-1",
                &[
                    "homeboy".to_string(),
                    "agent-task".to_string(),
                    "run-plan".to_string(),
                ],
            )
            .expect("bind accepted job before receipt");

            let intent = checkpoint.intent_for_current_action();
            let recovered = ProductionLabStagingOperations
                .recover_stage(&request, &checkpoint, &intent)
                .expect("recover accepted dispatch")
                .expect("recovered dispatch effect");
            assert!(matches!(
                recovered,
                LabStagingStageEffect::Dispatch(ref job_id) if job_id == "runner-job-accepted"
            ));
            let receipt = homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
                DurableLabDispatchReceipt,
            >(
                &request.recipe.run_id,
                DURABLE_LAB_DISPATCH_RECEIPT_ATTACHMENT_KIND,
            )
            .expect("reconstructed dispatch receipt");
            assert_eq!(receipt.payload.runner_job_id, "runner-job-accepted");
            assert!(receipt.payload.daemon_lease_id.is_none());
            assert!(receipt.payload.reservation_job_id.is_none());
        });
    }

    #[test]
    fn lab_routing_is_ready_only_after_production_enablement() {
        crate::test_support::with_isolated_home(|_| {
            clear_installed_adapter();
            assert!(
                require_production_adapter().is_err(),
                "an uninstalled adapter fails closed"
            );
            register();
            assert!(
                !routing_ready(),
                "registration alone keeps routing disabled"
            );
            enable_production_routing();
            assert!(routing_ready());
            clear_installed_adapter();
        });
    }

    #[test]
    fn recipe_round_trips_secret_names_without_values_and_reconstructs_borrowed_request() {
        crate::test_support::with_isolated_home(|_| {
            let run_id = "recipe-round-trip";
            submit_recipe_run(run_id);
            // The private recipe keeps the controller's materialization sources.
            let plan = json!({
                "schema": "homeboy/agent-task-plan/v1",
                "plan_id": "recipe-round-trip-plan",
                "tasks": [{
                    "task_id": "task-1",
                    "executor": { "config": {
                        "provider_plugin_paths": ["/controller/provider/plugin"],
                        "runtime_overlays": [{
                            "kind": "bundled-library",
                            "library": "runtime-library",
                            "source": "/controller/runtime-library",
                            "strategy": "scoped-bundle"
                        }]
                    }}
                }]
            });
            let args = ["agent-task", "run-plan", "--plan", &plan.to_string()]
                .map(str::to_string)
                .to_vec();
            let request = recipe_request(
                Some(recipe_command()),
                &args,
                HashMap::from([("PUBLIC_FLAG".to_string(), "enabled".to_string())]),
            );
            let recipe = persist_lab_staging_recipe(run_id, "lab-1", &request).expect("persist");
            let loaded = load_lab_staging_recipe(run_id).expect("load");
            assert_eq!(loaded.recipe, recipe);
            let execution: LabStagingExecutionRequest = loaded.into();
            assert_eq!(execution.recipe.normalized_args, args);
            assert_eq!(execution.recipe.runner_id, "lab-1");
            assert_eq!(
                execution.recipe.source_path,
                Some(PathBuf::from("/work/source"))
            );
            assert_eq!(execution.recipe.job_override_env["PUBLIC_FLAG"], "enabled");
            assert!(!execution
                .recipe
                .job_override_env
                .contains_key("AGENT_TOKEN"));
            assert_eq!(execution.recipe.secret_env_names, vec!["AGENT_TOKEN"]);
        });
    }

    #[test]
    fn malformed_recipe_diagnostic_is_visible_after_run_cancellation() {
        crate::test_support::with_isolated_home(|_| {
            let run_id = "malformed-recipe-after-cancel";
            submit_recipe_run(run_id);
            let store =
                homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .expect("lifecycle store");
            let recipe_path = homeboy_core::paths::homeboy_data()
                .expect("data root")
                .join("agent-task-runs")
                .join(run_id)
                .join("private/lab-staging-recipe.json");
            std::fs::create_dir_all(recipe_path.parent().expect("private directory"))
                .expect("create private directory");
            std::fs::write(&recipe_path, br#"{"payload":"secret-marker",broken}"#)
                .expect("write malformed recipe fixture");

            assert!(load_lab_staging_recipe_in_store(&store, run_id).is_err());
            homeboy_agents::agent_task_lifecycle::cancel_run_in_store(
                &store,
                run_id,
                Some("fixture cancellation"),
            )
            .expect("cancel run after staging error");

            let status = homeboy_agents::agent_task_lifecycle::status_in_store(&store, run_id)
                .expect("status after cancellation");
            let diagnostic = &status.metadata()["lab_staging_diagnostic"];
            assert_eq!(diagnostic["cause"], "json_parse");
            assert_eq!(diagnostic["field_status"], "unknown");
            assert!(diagnostic["field"].is_null());
            assert_eq!(diagnostic["phase"], "loading_recipe");
            assert_eq!(
                diagnostic["attachment_kind"],
                LAB_STAGING_RECIPE_ATTACHMENT_KIND
            );
            assert_eq!(diagnostic["parse"]["category"], "data");
            assert!(diagnostic["parse"]["line"].as_u64().is_some());
            assert!(diagnostic["parse"]["column"].as_u64().is_some());

            let status_json = serde_json::to_string(&status).expect("serialize status");
            assert!(!status_json.contains("secret-marker"));
            assert!(!status_json.contains("private/lab-staging-recipe"));
        });
    }

    #[test]
    fn recipe_rejects_inline_secrets_and_non_agent_task_or_mismatched_identity() {
        let args = vec!["agent-task".to_string(), "run-plan".to_string()];
        let inline = recipe_request(
            Some(recipe_command()),
            &args,
            HashMap::from([("AGENT_TOKEN".to_string(), "private-marker".to_string())]),
        );
        let error =
            LabStagingRecipe::from_request("run", "lab", &inline).expect_err("secret rejected");
        assert!(!error.message.contains("private-marker"));

        let wrong_args = vec!["review".to_string()];
        let wrong_shape = recipe_request(Some(recipe_command()), &wrong_args, HashMap::new());
        assert!(LabStagingRecipe::from_request("run", "lab", &wrong_shape).is_err());

        let mut recipe = LabStagingRecipe::from_request(
            "run",
            "lab-1",
            &recipe_request(Some(recipe_command()), &args, HashMap::new()),
        )
        .expect("recipe");
        recipe.secret_env_names = vec!["AGENT_TOKEN".to_string(), "AGENT_TOKEN".to_string()];
        assert!(recipe.validate().is_err());

        let mut mismatched = recipe_request(Some(recipe_command()), &args, HashMap::new());
        mismatched.placement_decision = homeboy_core::lab_routing::compatibility_placement_decision(
            homeboy_lab_contract::Placement::Lab,
            Some("other-lab"),
            false,
        );
        assert!(LabStagingRecipe::from_request("run", "lab", &mismatched).is_err());
    }

    #[test]
    fn each_staging_requirement_fails_under_its_own_name() {
        let args = vec!["agent-task".to_string(), "run-plan".to_string()];
        let valid = || {
            LabStagingRecipe::from_request(
                "run",
                "lab-1",
                &recipe_request(Some(recipe_command()), &args, HashMap::new()),
            )
            .expect("recipe")
        };

        let mut wrong_schema = valid();
        wrong_schema.schema = "homeboy/lab-staging-recipe/v99".to_string();
        let error = wrong_schema.validate().expect_err("schema rejected");
        assert_eq!(error.details["field"], "lab_staging_recipe.schema");
        assert!(error.message.contains("homeboy/lab-staging-recipe/v99"));

        let mut unbound_run = valid();
        unbound_run.run_id = "   ".to_string();
        assert_eq!(
            unbound_run.validate().expect_err("run rejected").details["field"],
            "lab_staging_recipe.run_id"
        );

        let mut unbound_runner = valid();
        unbound_runner.runner_id = String::new();
        assert_eq!(
            unbound_runner
                .validate()
                .expect_err("runner rejected")
                .details["field"],
            "lab_staging_recipe.runner_id"
        );

        let mut local_only = valid();
        local_only.command.portable = false;
        let error = local_only.validate().expect_err("portability rejected");
        assert_eq!(error.details["field"], "lab_staging_recipe.command");
        assert!(error.message.contains(&local_only.command.hot_label));

        let mut empty_argv = valid();
        empty_argv.normalized_args.clear();
        assert_eq!(
            empty_argv.validate().expect_err("argv rejected").details["field"],
            "lab_staging_recipe.normalized_args"
        );

        // Only controller materialization requires the source path, so the same
        // recipe is rejected by `validate` and accepted by the runner-staging
        // form that has already replaced it.
        let mut no_source = valid();
        no_source.source_path = None;
        assert_eq!(
            no_source.validate().expect_err("source rejected").details["field"],
            "lab_staging_recipe.source_path"
        );
        no_source
            .validate_for_runner_staging()
            .expect("runner staging does not require the controller source path");

        // Regression for #16166: a relative source path (`--path .` recorded
        // verbatim) resolves against the staging daemon's working directory
        // instead of the operator's checkout, so every later Git evidence read
        // runs in the wrong place. Both validation forms must reject it with
        // the recorded value named.
        let mut relative_source = valid();
        relative_source.source_path = Some(PathBuf::from("."));
        let error = relative_source
            .validate()
            .expect_err("relative source path rejected");
        assert_eq!(error.details["field"], "lab_staging_recipe.source_path");
        assert!(error.message.contains("absolute controller source path"));
        assert!(error.message.contains('.'));
        assert_eq!(
            relative_source
                .validate_for_runner_staging()
                .expect_err("relative source path rejected for runner staging")
                .details["field"],
            "lab_staging_recipe.source_path"
        );
    }

    #[test]
    fn prepare_recipe_lookup_failure_terminalizes_the_parent_with_retry_metadata() {
        crate::test_support::with_isolated_home(|_| {
            let run_id = "prepare-plan-lookup-failure";
            submit_recipe_run(run_id);
            let args = vec!["agent-task".to_string(), "run-plan".to_string()];
            persist_lab_staging_recipe(
                run_id,
                "lab-1",
                &recipe_request(Some(recipe_command()), &args, HashMap::new()),
            )
            .expect("persist recipe");
            let attachment = homeboy_agents::agent_task_lifecycle::load_private_run_attachment::<
                LabStagingRecipe,
            >(run_id, LAB_STAGING_RECIPE_ATTACHMENT_KIND)
            .expect("recipe attachment");
            let plan = homeboy_agents::agent_task_lifecycle::load_controller_plan(run_id)
                .expect("durable plan");
            std::fs::remove_file(
                homeboy_core::paths::homeboy_data()
                    .expect("data root")
                    .join("agent-task-runs")
                    .join(run_id)
                    .join("private/lab-staging-recipe.json"),
            )
            .expect("remove recipe to force real authoritative lookup failure");
            let envelope = LabStagingDispatchEnvelope::new(
                run_id,
                "lab-1",
                LabStagingInputRef::AgentTaskAttempt {
                    run_id: run_id.to_string(),
                    recipe: LabStagingRecipeRef::from_authority(attachment.payload_digest, &plan)
                        .expect("recipe reference"),
                },
            );

            LabStagingDispatchDriver
                .prepare(serde_json::to_value(envelope).expect("serialize envelope"))
                .expect_err("missing recipe must fail before staging");

            let record =
                homeboy_agents::agent_task_lifecycle::reconcile_status(run_id).expect("parent");
            assert!(matches!(
                record.state(),
                homeboy_lifecycle_contract::RunExecutionState::Failed
            ));
            assert_eq!(
                record.runner_phase().failure()["phase"],
                "lab_staging_prepare"
            );
            assert_eq!(
                record.runner_phase().failure()["provider_executions_consumed"],
                0
            );
            assert!(!routing_ready());
        });
    }

    #[test]
    fn durable_dispatch_reasserts_materialized_rig_registry() {
        let env = durable_runtime_rig_registry_env(&json!({
            "rig_registry_root": "/runner/job-artifacts/rig-registry"
        }));

        assert_eq!(
            env.get(homeboy_core::paths::RIG_REGISTRY_ROOT_ENV),
            Some(&"/runner/job-artifacts/rig-registry".to_string())
        );
        assert!(durable_runtime_rig_registry_env(&json!({
            "rig_registry_root": null
        }))
        .is_empty());
    }

    #[test]
    fn staging_public_error_preserves_safe_typed_cause() {
        let error = Error::validation_invalid_argument(
            "rig",
            "runner dispatch cannot materialize selected rig package",
            Some("fixture-rig".to_string()),
            None,
        );
        let projected = LabStagingDispatchDriver.public_error(&error);

        assert_eq!(
            projected.message,
            "Invalid argument 'rig': runner dispatch cannot materialize selected rig package"
        );
        assert_eq!(projected.data["code"], "validation.invalid_argument");
        assert_eq!(projected.data["details"]["field"], "rig");
    }

    #[test]
    fn recipe_load_requires_existing_attempt_plan_and_immutable_attachment() {
        crate::test_support::with_isolated_home(|_| {
            assert!(load_lab_staging_recipe("missing-attempt").is_err());
            let run_id = "recipe-conflict";
            submit_recipe_run(run_id);
            let args = vec!["agent-task".to_string(), "run-plan".to_string()];
            let request = recipe_request(Some(recipe_command()), &args, HashMap::new());
            persist_lab_staging_recipe(run_id, "lab-1", &request).expect("persist");
            assert!(persist_lab_staging_recipe(run_id, "lab-2", &request).is_err());
            let record =
                homeboy_agents::agent_task_lifecycle::reconcile_status(run_id).expect("record");
            std::fs::remove_file(record.plan_path).expect("remove durable plan");
            assert!(load_lab_staging_recipe(run_id).is_err());
        });
    }

    /// Fixture for the Gutenberg-sized failure: the source snapshot alone
    /// pushes `HOMEBOY_LAB_OFFLOAD_METADATA` past the inline env budget.
    fn oversized_durable_dispatch_inputs(
        remote_cwd: &str,
        lease: (&str, &str),
        build_identity: Option<&str>,
    ) -> (LabStagingExecutionRequest, Value, Vec<String>) {
        let request = execution_request();
        let runtime_output = json!({
            "synced_rigs": [{ "rig_id": "fixture-rig" }],
            "rig_registry_root": format!("{remote_cwd}/rigs"),
            "extension_overlays": [{
                "id": "agent-runtime",
                "remote_path": "/runner/job/agent-runtime",
                "content_hash": "a".repeat(64),
            }],
            "extension_runtime_home": "/runner/job/home",
        });
        let mut lab_metadata = json!({
            "schema": "homeboy/lab-offload/v1",
            "runner_id": "lab-1",
            "remote_workspace": remote_cwd,
            "workspace_mapping": { "workspaces": [] },
            "source_snapshot": { "payload": "x".repeat(12 * 1024) },
        });
        let dispatch_command = vec!["/runner/bin/homeboy".to_string(), "run".to_string()];
        lab_metadata["execution_bundle"] = durable_execution_bundle(
            &request,
            remote_cwd,
            &runtime_output,
            &lab_metadata,
            DurableBundleExecutable {
                homeboy_path: "/runner/bin/homeboy",
                verified_build_identity: build_identity,
                dispatch_command: &dispatch_command,
            },
            lease,
        );
        (request, lab_metadata, dispatch_command)
    }

    #[test]
    fn durable_dispatch_carries_the_execution_bundle_for_oversized_provenance() {
        crate::test_support::with_isolated_home(|_| {
            let workspace = tempfile::tempdir().expect("workspace");
            let remote_cwd = workspace.path().join("workspace");
            std::fs::create_dir_all(homeboy_lab_contract::lab_workspace_artifact_dir(
                &remote_cwd.display().to_string(),
            ))
            .expect("artifact root");
            let remote_cwd = remote_cwd.display().to_string();
            let identity = homeboy_core::build_identity::current().display;
            let (request, lab_metadata, dispatch_command) = oversized_durable_dispatch_inputs(
                &remote_cwd,
                ("lease-1", "reservation-1"),
                Some(&identity),
            );

            let (_, env) = durable_dispatch_env(&request, &lab_metadata, Vec::new(), &json!({}))
                .expect("durable env");

            assert!(
                env[homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV].len() > 8 * 1024,
                "fixture must exceed the inline provenance budget"
            );
            assert_eq!(env["HOMEBOY_COMMAND"], "/runner/bin/homeboy");
            assert!(crate::execution_bundle::validate_bundle_env(
                &env,
                &dispatch_command,
                &request.recipe.command.required_extensions,
            ));
            let staged = crate::execution::child_provenance_env(env, "{}".to_string())
                .expect("oversized provenance is staged by reference");
            assert!(staged[homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV].len() < 8 * 1024);
        });
    }

    #[test]
    fn durable_dispatch_without_a_bundle_cannot_stage_oversized_provenance() {
        crate::test_support::with_isolated_home(|_| {
            let (request, mut lab_metadata, _) =
                oversized_durable_dispatch_inputs("/runner/ws", ("lease-1", "reservation-1"), None);
            // The pre-fix durable dispatch never published a bundle.
            lab_metadata
                .as_object_mut()
                .expect("metadata object")
                .remove("execution_bundle");

            let (_, env) = durable_dispatch_env(&request, &lab_metadata, Vec::new(), &json!({}))
                .expect("durable env");
            let error = crate::execution::child_provenance_env(env, "{}".to_string())
                .expect_err("no bundle means no safe provenance reference");

            assert!(error
                .message
                .contains("execution bundle is missing or invalid"));
        });
    }

    #[test]
    fn durable_dispatch_bundle_beats_job_override_authority() {
        crate::test_support::with_isolated_home(|_| {
            let (mut request, lab_metadata, _) = oversized_durable_dispatch_inputs(
                "/runner/ws",
                ("lease-1", "reservation-1"),
                Some("homeboy 1.0.0"),
            );
            request.recipe.job_override_env = HashMap::from([
                ("HOMEBOY_COMMAND".to_string(), "/tmp/evil".to_string()),
                (
                    crate::execution_bundle::LAB_EXECUTION_BUNDLE_ENV.to_string(),
                    "{}".to_string(),
                ),
            ]);

            let (_, env) = durable_dispatch_env(&request, &lab_metadata, Vec::new(), &json!({}))
                .expect("durable env");

            assert_eq!(env["HOMEBOY_COMMAND"], "/runner/bin/homeboy");
            assert_eq!(
                serde_json::from_str::<Value>(
                    &env[crate::execution_bundle::LAB_EXECUTION_BUNDLE_ENV]
                )
                .expect("bundle"),
                lab_metadata["execution_bundle"]
            );
        });
    }
}
