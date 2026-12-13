//! Lab runner routing and handoff contracts used by `homeboy-core` and
//! the optional `homeboy-lab-runner` feature crate. Re-exported at the
//! `homeboy-lab-contract` crate root.
//!
//! Runner is an optional Lab-offload feature; core must not depend on runner
//! *behavior*. Generic runner concepts are canonical in
//! `homeboy-runner-contract`; this module owns only Lab-specific runner policy
//! and handoff contracts.
//!
//! [`Placement`] describes the requested execution location, read by core's
//! Lab routing and by the runner's Lab selection.

mod execution_placement;
mod placement;

pub use execution_placement::{
    EffectiveExecutionPlacement, ExecutionPlacementDecision, ExecutionPlacementFallback,
    ExecutionPlacementIdentity, ExecutionPlacementOutcome, ExecutionPlacementOverrideAuthorization,
    ExecutionPlacementRequirement, ExecutionPlacementRunnerSelection, RunnerSelectionSource,
    CONTROLLER_LOCAL_SUBMISSION_POLICY_ID,
};
pub use placement::Placement;

use std::collections::{BTreeMap, BTreeSet};

use homeboy_runner_contract::{
    RunnerCapabilityPreflight, RunnerRequiredTool, RunnerWorkspaceSyncMode,
};
use serde::{Deserialize, Serialize};

/// Bump only on a breaking controller↔runner wire change.
pub const LAB_CONTRACT_VERSION: u32 = 7;

/// Options controlling how a runner workspace is synced before a job runs.
#[derive(Debug, Clone, Default)]
pub struct RunnerWorkspaceSyncOptions {
    pub path: String,
    pub mode: RunnerWorkspaceSyncMode,
    pub controller_routed_git: bool,
    pub changed_since_base: Option<String>,
    pub git_fetch_refs: Vec<String>,
    pub snapshot_includes: Vec<String>,
    /// Transfer an already-sealed resource tree without workspace filters or
    /// symlink dereferencing. Only supported for filesystem snapshots.
    pub exact_snapshot: bool,
    pub allow_dirty_lab_workspace: bool,
    /// Explicit validation-dependency selection from the command settings.
    /// `None` preserves manifest discovery; `Some`, including an empty list,
    /// replaces it for this invocation.
    pub validation_dependency_ids: Option<Vec<String>>,
    /// Opaque job-owned token folded into the deterministic remote workspace
    /// path so two distinct executions at the same source HEAD never share a
    /// mutable remote checkout.
    ///
    /// Without this, the git-mode remote path is keyed only on
    /// `(source path, HEAD)`, so a later unrelated job reuses the earlier job's
    /// workspace directory and can observe or delete its state. Every Lab
    /// execution supplies this token; callers that explicitly opt into a stable
    /// identity must reject an already-owned path before materialization.
    pub run_isolation_token: Option<String>,
}

/// A lab runner capability prepared from a contract, ready to preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedLabRunnerCapability {
    pub command: String,
    pub required_tools: Vec<RunnerRequiredTool>,
    /// Declared workload capabilities retained from the command contract.
    /// Consumers that have a capability inventory can make admission decisions
    /// without reconstructing the original command contract.
    pub required_capabilities: Vec<String>,
}

impl From<PreparedLabRunnerCapability> for RunnerCapabilityPreflight {
    fn from(plan: PreparedLabRunnerCapability) -> Self {
        Self {
            command: plan.command.to_string(),
            required_tools: plan.required_tools,
            required_commands: Vec::new(),
            required_tool_capabilities: Vec::new(),
            required_toolchain_probes: Vec::new(),
            // Capability IDs are opaque to the runner core. Providers and
            // extensions advertise their IDs through the runner inventory.
            required_components: plan.required_capabilities,
            required_env: Vec::new(),
            timeout: None,
        }
    }
}

/// The capability contract a lab runner must satisfy for a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabRunnerCapabilityContract {
    pub command: String,
    pub required_tools: Vec<RunnerRequiredTool>,
    pub required_capabilities: Vec<String>,
}

/// How a lab runner capability gate is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabRunnerGateMode {
    Automatic,
    Explicit,
}

/// The outcome of evaluating a lab runner capability gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabRunnerGateDecision {
    Eligible,
    Missing {
        runner_id: String,
        command: String,
        missing_tools: Vec<RunnerRequiredTool>,
        reason: String,
        remediation: Vec<String>,
    },
}

/// A versioned Lab contract required by a controller or advertised by an
/// executing runner/daemon. Versions are explicit compatibility declarations,
/// not inferred from a Homeboy semver or commit relationship.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct LabCapabilityVersion {
    pub id: String,
    pub version: u32,
}

/// The complete set of Lab contracts every current handoff requires.
///
/// Keep these names protocol-focused. Product-specific capabilities belong in
/// the caller's own contract, not in the generic Lab admission handshake.
pub fn required_lab_handoff_capabilities() -> Vec<LabCapabilityVersion> {
    [
        "daemon-protocol",
        "workspace-materialization",
        "lifecycle-gate-execution",
        "result-schema",
        "artifact-transport",
    ]
    .into_iter()
    .map(|id| LabCapabilityVersion {
        id: id.to_string(),
        version: 1,
    })
    .collect()
}

/// Optional readiness contract: resolve an executable without invoking a probe.
pub const GATE_READINESS_RESOLVE_ONLY_CAPABILITY: &str = "gate-readiness-resolve-only";

/// Gate resource handling preserves validated in-tree relative symlinks.
pub const GATE_EXTENSION_RELATIVE_SYMLINKS: &str = "extension_inputs.relative_symlinks";

/// Daemon-owned before/after resource evidence on managed Lab jobs.
pub const LAB_HOST_TELEMETRY_CAPABILITY: &str = "lab-host-telemetry";
pub const LAB_HOST_TELEMETRY_KEY: &str = "lab_host_telemetry";
pub const LAB_HOST_TELEMETRY_VERSION_KEY: &str = "lab_host_telemetry_version";

/// Controller facts for one managed Lab dispatch. Daemon and collector
/// identity are never supplied by the controller.
#[derive(Debug, Serialize, Deserialize)]
pub struct LabHostTelemetryRequest {
    pub controller: String,
    pub command_build: Option<String>,
    pub transport: Option<homeboy_runner_contract::RunnerTunnelMode>,
    pub has_workspace_artifacts: bool,
    pub controller_setup_ms: Option<u64>,
}

/// Homeboy-owned artifacts live beside a materialized checkout.
pub fn lab_workspace_artifact_dir(workspace: &str) -> String {
    format!("{}-homeboy-artifacts", workspace.trim_end_matches('/'))
}

/// Conditionally negotiated runner contracts, not universal handoff requirements.
pub fn runner_optional_capabilities() -> Vec<LabCapabilityVersion> {
    [
        GATE_READINESS_RESOLVE_ONLY_CAPABILITY,
        GATE_EXTENSION_RELATIVE_SYMLINKS,
    ]
    .into_iter()
    .map(|id| LabCapabilityVersion {
        id: id.to_string(),
        version: 1,
    })
    .collect()
}

/// Capability id for `daemon ensure-running --replacement-operation-id`.
pub const DAEMON_ENSURE_RUNNING_OPERATION_ID_CAPABILITY: &str =
    "daemon-ensure-running-operation-id";

/// The conditionally-needed daemon recovery contracts a runner may advertise.
///
/// These are NOT part of [`required_lab_handoff_capabilities`]: they are
/// recovery contracts negotiated only when a controller must repair a remote
/// daemon, not admission requirements every ordinary handoff needs. A runner
/// that omits them can still execute work; controllers that need the recovery
/// path require the typed capability. Keep these names protocol-focused.
pub fn daemon_recovery_capabilities() -> Vec<LabCapabilityVersion> {
    [DAEMON_ENSURE_RUNNING_OPERATION_ID_CAPABILITY]
        .into_iter()
        .map(|id| LabCapabilityVersion {
            id: id.to_string(),
            version: 1,
        })
        .collect()
}

/// Decide whether a remote daemon advertises a recovery capability.
pub fn daemon_recovery_capability_advertised(
    advertised: Option<&[LabCapabilityVersion]>,
    capability_id: &str,
) -> bool {
    advertised.is_some_and(|capabilities| {
        capabilities
            .iter()
            .any(|capability| capability.id == capability_id)
    })
}

/// Runtime provenance and wire contract advertised by a Lab participant.
/// Build provenance is informational unless exact-build policy is requested.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabRuntimeIdentity {
    pub build_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lab_contract_version: Option<u32>,
    pub source_revision: String,
    pub clean: bool,
}

/// The independently verified relationship between a requested controller
/// source revision and the executing runner source revision.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LabRuntimeAncestry {
    ExactSource,
    VerifiedNewerDescendant,
    Older,
    Diverged,
    Unknown,
}

/// The controller requirement and runner/daemon evidence that participate in a
/// single Lab handoff admission decision.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabCapabilityHandshake {
    pub controller: LabRuntimeIdentity,
    pub required_capabilities: Vec<LabCapabilityVersion>,
    pub runner_command: LabRuntimeIdentity,
    pub runner_command_capabilities: Vec<LabCapabilityVersion>,
    pub daemon: LabRuntimeIdentity,
    pub daemon_capabilities: Vec<LabCapabilityVersion>,
    pub ancestry: LabRuntimeAncestry,
}

/// Normalize the optional product-name prefix used by Homeboy version output.
pub fn normalize_homeboy_build_identity(identity: &str) -> &str {
    let identity = identity.trim();
    identity
        .strip_prefix("homeboy")
        .filter(|suffix| suffix.is_empty() || suffix.starts_with(char::is_whitespace))
        .unwrap_or(identity)
        .trim()
}

impl LabCapabilityHandshake {
    /// Positive evidence of drift between the two runner-side binaries.
    pub fn daemon_command_skew(&self) -> Option<(&str, &str)> {
        let daemon = normalize_homeboy_build_identity(&self.daemon.build_identity);
        let command = normalize_homeboy_build_identity(&self.runner_command.build_identity);
        (!daemon.is_empty() && !command.is_empty() && daemon != command)
            .then_some((daemon, command))
    }
}

/// Serialized record of a Lab capability negotiation. Persist this unchanged
/// from preflight through reservation and execution so all phases use one
/// decision rather than recomputing against drifting runtime state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabCapabilityNegotiationProvenance {
    pub schema: String,
    pub controller_requirement: LabRuntimeIdentity,
    pub executed_runner_command: LabRuntimeIdentity,
    pub active_daemon: LabRuntimeIdentity,
    pub ancestry: LabRuntimeAncestry,
    pub negotiated_capabilities: Vec<LabCapabilityVersion>,
    pub compatible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejection_reason: Option<String>,
}

/// Typed reason for refusing a Lab handoff.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LabAdmissionRejection {
    LabContractVersionMismatch,
    CapabilityIncompatible,
    AdmissionProbeUnavailable,
    ExactBuildMismatch,
    DaemonCommandBuildMismatch,
}

/// Result of a fail-closed Lab capability admission decision.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabCapabilityAdmission {
    pub compatible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_code: Option<LabAdmissionRejection>,
    pub provenance: LabCapabilityNegotiationProvenance,
}

/// Evaluate a controller-to-Lab handoff using contract and capability evidence.
/// Missing contract versions are accepted only when capabilities cover the workload.
pub fn negotiate_lab_capability_handshake(
    handshake: &LabCapabilityHandshake,
) -> LabCapabilityAdmission {
    admit_lab_runner(handshake, false)
}

/// Admit a runner by contract and capabilities, with optional exact-build fencing.
pub fn admit_lab_runner(
    handshake: &LabCapabilityHandshake,
    require_exact: bool,
) -> LabCapabilityAdmission {
    let controller_version = handshake
        .controller
        .lab_contract_version
        .unwrap_or(LAB_CONTRACT_VERSION);
    let mut rejection_code = None;
    let mut rejection_reason = [&handshake.runner_command, &handshake.daemon]
        .into_iter()
        .find_map(|runtime| {
            let version = runtime.lab_contract_version.unwrap_or(LAB_CONTRACT_VERSION);
            (version != controller_version).then(|| {
                rejection_code = Some(LabAdmissionRejection::LabContractVersionMismatch);
                format!("lab_contract_version_mismatch: controller Lab contract version {controller_version}, runner Lab contract version {version}; update the runner with `homeboy runner connect <runner-id>`, which installs the controller's release on it, then retry")
            })
        });

    if rejection_reason.is_none() {
        if let Some((daemon, command)) = handshake.daemon_command_skew() {
            rejection_code = Some(LabAdmissionRejection::DaemonCommandBuildMismatch);
            rejection_reason = Some(format!(
                "daemon Homeboy {daemon} differs from homeboy_path Homeboy {command}"
            ));
        }
    }

    let required = capability_versions(&handshake.required_capabilities);
    if rejection_reason.is_none()
        && (handshake
            .required_capabilities
            .iter()
            .any(|capability| capability.id.trim().is_empty())
            || required.len()
                != handshake
                    .required_capabilities
                    .iter()
                    .map(|capability| capability.id.as_str())
                    .collect::<BTreeSet<_>>()
                    .len())
    {
        rejection_reason =
            Some("controller capability requirements are incomplete or contradictory".to_string());
    }
    let command = advertised_capability_versions(&handshake.runner_command_capabilities);
    let daemon = advertised_capability_versions(&handshake.daemon_capabilities);
    let negotiated_capabilities = required
        .iter()
        .filter(|&(id, version)| {
            command
                .get(id)
                .is_some_and(|versions| versions.contains(version))
                && daemon
                    .get(id)
                    .is_some_and(|versions| versions.contains(version))
        })
        .map(|(id, version)| LabCapabilityVersion {
            id: id.clone(),
            version: *version,
        })
        .collect();

    if rejection_reason.is_none() {
        for (id, version) in &required {
            if !command
                .get(id)
                .is_some_and(|versions| versions.contains(version))
                || !daemon
                    .get(id)
                    .is_some_and(|versions| versions.contains(version))
            {
                rejection_reason = Some(format!(
                    "required capability `{id}` version {version} is not advertised by both runner command and active daemon"
                ));
                break;
            }
        }
    }

    if rejection_reason.is_none()
        && require_exact
        && handshake.controller.build_identity != handshake.runner_command.build_identity
    {
        rejection_code = Some(LabAdmissionRejection::ExactBuildMismatch);
        rejection_reason =
            Some("exact_build_mismatch: require_exact requires the controller build".to_string());
    }
    let compatible = rejection_reason.is_none();
    LabCapabilityAdmission {
        compatible,
        rejection_code: rejection_code
            .or_else(|| (!compatible).then_some(LabAdmissionRejection::CapabilityIncompatible)),
        provenance: LabCapabilityNegotiationProvenance {
            schema: "homeboy/lab-capability-negotiation/v1".to_string(),
            controller_requirement: handshake.controller.clone(),
            executed_runner_command: handshake.runner_command.clone(),
            active_daemon: handshake.daemon.clone(),
            ancestry: handshake.ancestry,
            negotiated_capabilities,
            compatible,
            rejection_reason,
        },
    }
}

fn capability_versions(capabilities: &[LabCapabilityVersion]) -> BTreeMap<String, u32> {
    let mut versions = BTreeMap::new();
    for capability in capabilities {
        // Conflicting duplicate declarations are deliberately absent from the
        // result, so they cannot accidentally satisfy a requirement.
        match versions.get(&capability.id) {
            Some(previous) if *previous != capability.version => {
                versions.remove(&capability.id);
            }
            Some(_) => {}
            None => {
                versions.insert(capability.id.clone(), capability.version);
            }
        }
    }
    versions
}

fn advertised_capability_versions(
    capabilities: &[LabCapabilityVersion],
) -> BTreeMap<String, BTreeSet<u32>> {
    let mut versions = BTreeMap::new();
    for capability in capabilities {
        versions
            .entry(capability.id.clone())
            .or_insert_with(BTreeSet::new)
            .insert(capability.version);
    }
    versions
}

#[cfg(test)]
mod capability_handshake_tests {
    use super::*;

    fn identity(build: &str, source: &str) -> LabRuntimeIdentity {
        LabRuntimeIdentity {
            build_identity: build.to_string(),
            lab_contract_version: Some(LAB_CONTRACT_VERSION),
            source_revision: source.to_string(),
            clean: true,
        }
    }

    fn handshake(ancestry: LabRuntimeAncestry) -> LabCapabilityHandshake {
        let capabilities = required_lab_handoff_capabilities();
        LabCapabilityHandshake {
            controller: identity("homeboy 1.0.0+controller", "a"),
            required_capabilities: capabilities.clone(),
            runner_command: identity("homeboy 1.0.1+runner", "b"),
            runner_command_capabilities: capabilities.clone(),
            daemon: identity("homeboy 1.0.1+runner", "b"),
            daemon_capabilities: capabilities,
            ancestry,
        }
    }

    #[test]
    fn admission_is_contract_based() {
        for (name, same_build, version, missing_capability, require_exact, reason) in [
            (
                "same build",
                true,
                Some(LAB_CONTRACT_VERSION),
                false,
                false,
                None,
            ),
            (
                "different build",
                false,
                Some(LAB_CONTRACT_VERSION),
                false,
                false,
                None,
            ),
            (
                "different contract",
                false,
                Some(LAB_CONTRACT_VERSION + 1),
                false,
                false,
                Some("lab_contract_version_mismatch:"),
            ),
            (
                "missing capability",
                false,
                Some(LAB_CONTRACT_VERSION),
                true,
                false,
                Some("required capability"),
            ),
            (
                "exact opt-in",
                false,
                Some(LAB_CONTRACT_VERSION),
                false,
                true,
                Some("exact_build_mismatch:"),
            ),
            ("legacy covered", false, None, false, false, None),
            (
                "legacy uncovered",
                false,
                None,
                true,
                false,
                Some("required capability"),
            ),
        ] {
            let mut handshake = handshake(LabRuntimeAncestry::Unknown);
            if same_build {
                handshake.runner_command = handshake.controller.clone();
            }
            handshake.runner_command.lab_contract_version = version;
            handshake.daemon = handshake.runner_command.clone();
            if missing_capability {
                handshake.daemon_capabilities.pop();
            }
            let admission = admit_lab_runner(&handshake, require_exact);
            assert_eq!(admission.compatible, reason.is_none(), "{name}");
            if let Some(reason) = reason {
                assert_eq!(
                    admission.rejection_code,
                    Some(match reason {
                        "lab_contract_version_mismatch:" =>
                            LabAdmissionRejection::LabContractVersionMismatch,
                        "exact_build_mismatch:" => LabAdmissionRejection::ExactBuildMismatch,
                        _ => LabAdmissionRejection::CapabilityIncompatible,
                    }),
                    "{name}"
                );
                assert!(
                    admission
                        .provenance
                        .rejection_reason
                        .as_deref()
                        .unwrap()
                        .starts_with(reason),
                    "{name}"
                );
            }
        }
    }

    /// Negotiation needs every required capability at a required version on
    /// both runner surfaces; an extra capability version is fine, but the
    /// command and daemon must not advertise different builds.
    #[test]
    fn negotiation_requires_every_capability_at_a_supported_version() {
        let baseline = handshake(LabRuntimeAncestry::VerifiedNewerDescendant);
        let admission = negotiate_lab_capability_handshake(&baseline);
        assert!(admission.compatible);
        assert_eq!(
            admission.provenance.schema,
            "homeboy/lab-capability-negotiation/v1"
        );

        let mut removed = baseline.clone();
        removed.daemon_capabilities.pop();
        let mut incompatible = baseline.clone();
        incompatible.runner_command_capabilities[3].version = 2;
        let mut divergent = baseline.clone();
        divergent.daemon.build_identity = "homeboy 1.0.1+other".to_string();
        assert_eq!(
            negotiate_lab_capability_handshake(&divergent).rejection_code,
            Some(LabAdmissionRejection::DaemonCommandBuildMismatch)
        );
        let mut newer = baseline.clone();
        let result_schema_v2 = LabCapabilityVersion {
            id: "result-schema".to_string(),
            version: 2,
        };
        newer
            .runner_command_capabilities
            .push(result_schema_v2.clone());
        newer.daemon_capabilities.push(result_schema_v2);

        for (name, handshake, compatible) in [
            ("missing capability", removed, false),
            ("unsupported version", incompatible, false),
            ("command/daemon build divergence", divergent, false),
            ("extra newer version", newer, true),
        ] {
            assert_eq!(
                negotiate_lab_capability_handshake(&handshake).compatible,
                compatible,
                "{name}"
            );
        }
    }
}

#[cfg(test)]
mod daemon_recovery_capability_tests {
    use super::*;

    #[test]
    fn recovery_capabilities_stay_out_of_the_admission_handshake() {
        let recovery = daemon_recovery_capabilities();
        let ids: BTreeSet<_> = recovery
            .iter()
            .map(|capability| capability.id.as_str())
            .collect();

        let handoff_capabilities = required_lab_handoff_capabilities();
        let handoff: BTreeSet<_> = handoff_capabilities
            .iter()
            .map(|capability| capability.id.as_str())
            .collect();
        assert!(
            ids.is_disjoint(&handoff),
            "recovery capabilities must not leak into the admission handshake"
        );
    }

    #[test]
    fn recovery_capability_requires_typed_advertisement() {
        let advertised: [LabCapabilityVersion; 1] = [LabCapabilityVersion {
            id: DAEMON_ENSURE_RUNNING_OPERATION_ID_CAPABILITY.to_string(),
            version: 1,
        }];
        assert!(daemon_recovery_capability_advertised(
            Some(advertised.as_slice()),
            DAEMON_ENSURE_RUNNING_OPERATION_ID_CAPABILITY,
        ));
        assert!(!daemon_recovery_capability_advertised(
            Some(&[]),
            DAEMON_ENSURE_RUNNING_OPERATION_ID_CAPABILITY,
        ));
        assert!(!daemon_recovery_capability_advertised(
            None,
            DAEMON_ENSURE_RUNNING_OPERATION_ID_CAPABILITY,
        ));
    }
}
