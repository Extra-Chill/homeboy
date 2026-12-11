use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::daemon_repair;
use homeboy_core::daemon::DaemonRepairStep;
use homeboy_core::error::{ActionSafety, ExecutableAction};
use homeboy_core::lab_offload::{LabRefusal, LabRefusalRunnerState, LabRefusingCheck};
use homeboy_core::runtime_promotion::RuntimePromotionWaitEvent;
use homeboy_core::{Error, ErrorCode, Result};

use super::{
    default_lab_runner_availability, load, status, LabOffloadCommand, LabRunnerGateMode, Runner,
    RunnerActiveJobSource, RunnerAvailability, RunnerConnectReport, RunnerStaleDaemonWarning,
    RunnerStatusReport, RunnerTunnelMode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabRunnerSelectionSource {
    Explicit,
    Default,
}

impl LabRunnerSelectionSource {
    pub(super) fn metadata_value(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Default => "automatic",
        }
    }

    pub(super) fn gate_mode(self) -> LabRunnerGateMode {
        match self {
            Self::Explicit => LabRunnerGateMode::Explicit,
            Self::Default => LabRunnerGateMode::Automatic,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LabRunnerSelection {
    pub(super) runner_id: String,
    pub(super) source: LabRunnerSelectionSource,
    pub(super) mode: RunnerTunnelMode,
}

#[derive(Debug, Clone)]
pub(super) enum LabRunnerPreparation {
    Ready {
        connect_authority: Option<RunnerConnectReport>,
    },
    FallBackLocal {
        refusal: LabRefusal,
    },
}

impl PartialEq for LabRunnerPreparation {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ready { .. }, Self::Ready { .. }) => true,
            (Self::FallBackLocal { refusal: left }, Self::FallBackLocal { refusal: right }) => {
                left == right
            }
            _ => false,
        }
    }
}

impl Eq for LabRunnerPreparation {}

/// A side-effect-free placement question. Wrappers call this before durable run
/// creation and setup; execution rechecks the same live admission facts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementReadinessRequest {
    /// Versioned public request contract. This typed surface was never
    /// released, so v2 is the first supported external schema.
    pub schema: String,
    pub runner_id: String,
    /// Only compiler-recognised invocations are accepted at the public
    /// boundary. Requirements are derived below, never supplied by callers.
    pub invocation: PlacementReadinessInvocation,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlacementReadinessInvocation {
    AgentTaskCook {
        provider: String,
        source_path: String,
        /// Optional serialized durable plan. v2 callers omit this; v3 callers
        /// let mutation-free preflight compile the same runner requirements as execution.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        durable_plan: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    CapabilityAudit {
        source_path: String,
        capability_id: String,
    },
}

/// The immutable admission contract shared by mutation-free preflight and the
/// execution path. Callers construct it before any setup; execution evaluates
/// it again against its fresh runner snapshot before reserving daemon capacity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabAdmissionPlan {
    /// The controller source that will be snapshotted and materialized on the
    /// runner. Keeping this in the compiled plan prevents readiness from
    /// validating a command detached from its workspace contract.
    pub source_path: std::path::PathBuf,
    pub capability: super::PreparedLabRunnerCapability,
    pub toolchain: Option<super::RunnerCapabilityPreflight>,
    /// Public preflight uses runner snapshots only and therefore reports
    /// executable extension probes as an explicit unknown/blocked condition.
    pub executable_probe_required: bool,
}

/// The sole typed route-to-command boundary for Lab admission. Public
/// placement supplies its invocation and observed provider decision; execution
/// supplies the command route selected by its normal command dispatcher.
pub enum RoutedLabAdmissionInput<'a> {
    Placement {
        invocation: &'a PlacementReadinessInvocation,
        provider_admission:
            Option<&'a homeboy_agents::agent_task_provider::AgentTaskProviderAdmissionPlan>,
    },
    Execution {
        command: &'a LabOffloadCommand,
    },
}

#[derive(Debug, Clone)]
pub struct RoutedLabAdmissionCommand {
    pub command: LabOffloadCommand,
    pub source_path: std::path::PathBuf,
}

pub(crate) fn build_routed_lab_admission_command(
    input: RoutedLabAdmissionInput<'_>,
    source_path: &std::path::Path,
) -> RoutedLabAdmissionCommand {
    let command = match input {
        RoutedLabAdmissionInput::Placement {
            invocation,
            provider_admission,
        } => {
            let (hot_label, extensions, required_capabilities) = match invocation {
                PlacementReadinessInvocation::AgentTaskCook { .. } => (
                    "agent-task cook",
                    provider_admission
                        .map(|plan| plan.required_extension_ids.clone())
                        .unwrap_or_default(),
                    vec!["extension_parity".to_string()],
                ),
                PlacementReadinessInvocation::CapabilityAudit { capability_id, .. } => {
                    ("audit capability", Vec::new(), vec![capability_id.clone()])
                }
            };
            homeboy_core::lab_routing::lab_offload_command_from_contract(
                homeboy_core::lab_contract::LabCommandContract::portable(
                    hot_label,
                    None,
                    !extensions.is_empty(),
                    &[],
                )
                .with_extra_required_capabilities(required_capabilities),
                extensions,
            )
        }
        RoutedLabAdmissionInput::Execution { command } => command.clone(),
    };
    RoutedLabAdmissionCommand {
        command,
        source_path: source_path.to_path_buf(),
    }
}

/// Compile every runner admission requirement from the trusted routed command.
/// Both execution and public preflight use this boundary so neither can omit a
/// command-prefix tool, extension probe, or opaque capability.
pub fn compile_lab_admission_plan(
    command: &LabOffloadCommand,
    source_path: &std::path::Path,
    command_prefix_required_tools: &[super::RunnerRequiredTool],
) -> Result<LabAdmissionPlan> {
    if !command.is_portable() {
        return Err(Error::validation_invalid_argument(
            "invocation",
            "placement invocation must compile to a portable Lab command",
            None,
            None,
        ));
    }
    let capability = super::prepare_lab_runner_capability(super::LabRunnerCapabilityContract {
        command: command.hot_label.clone(),
        required_tools: command_prefix_required_tools.to_vec(),
        required_capabilities: command
            .required_capabilities
            .iter()
            .map(|capability| capability.name.clone())
            .collect(),
    });
    let toolchain = crate::lab_capabilities::toolchain_readiness_preflight(command)?;
    Ok(LabAdmissionPlan {
        source_path: source_path.to_path_buf(),
        toolchain,
        capability,
        executable_probe_required: false,
    })
}

pub(crate) fn merge_runner_capability_preflight(
    target: &mut Option<super::RunnerCapabilityPreflight>,
    incoming: Option<super::RunnerCapabilityPreflight>,
) {
    let Some(incoming) = incoming else {
        return;
    };
    let target = target.get_or_insert_with(|| super::RunnerCapabilityPreflight {
        command: incoming.command.clone(),
        ..Default::default()
    });
    if target.command.is_empty() {
        target.command = incoming.command;
    }
    for tool in incoming.required_tools {
        if !target.required_tools.contains(&tool) {
            target.required_tools.push(tool);
        }
    }
    for command in incoming.required_commands {
        if !target.required_commands.contains(&command) {
            target.required_commands.push(command);
        }
    }
    for requirement in incoming.required_tool_capabilities {
        if !target.required_tool_capabilities.contains(&requirement) {
            target.required_tool_capabilities.push(requirement);
        }
    }
    for probe in incoming.required_toolchain_probes {
        if !target.required_toolchain_probes.contains(&probe) {
            target.required_toolchain_probes.push(probe);
        }
    }
    for component in incoming.required_components {
        if !target.required_components.contains(&component) {
            target.required_components.push(component);
        }
    }
    for name in incoming.required_env {
        if !target.required_env.contains(&name) {
            target.required_env.push(name);
        }
    }
    target.timeout = match (target.timeout, incoming.timeout) {
        (Some(current), Some(incoming)) => Some(current.min(incoming)),
        (current, incoming) => current.or(incoming),
    };
}

pub(crate) fn compile_execution_lab_admission_plan(
    command: &LabOffloadCommand,
    source_path: &std::path::Path,
    command_prefix_required_tools: &[super::RunnerRequiredTool],
) -> Result<LabAdmissionPlan> {
    let routed = build_routed_lab_admission_command(
        RoutedLabAdmissionInput::Execution { command },
        source_path,
    );
    compile_lab_admission_plan(
        &routed.command,
        &routed.source_path,
        command_prefix_required_tools,
    )
}

/// Add controller-owned durable task requirements to an already routed plan.
/// This is shared by public preflight and execution, so a ready snapshot cannot
/// omit a runner capability that execution will later reject.
pub fn project_durable_agent_task_capabilities(
    plan: &mut LabAdmissionPlan,
    durable_plan: Option<&homeboy_agents::agent_task_scheduler::AgentTaskPlan>,
) -> Result<()> {
    let Some(durable_plan) = durable_plan else {
        return Ok(());
    };
    for task in &durable_plan.tasks {
        let requirements = task.capability_requirements().map_err(|message| {
            Error::validation_invalid_argument(
                "capability_requirements",
                message,
                Some(task.task_id.clone()),
                Some(vec!["Use homeboy/agent-task-capability-requirements/v1 with explicit provider, runner, and attached-tool declarations.".to_string()]),
            )
        })?;
        plan.capability
            .required_capabilities
            .extend(requirements.runner);
    }
    plan.capability.required_capabilities.sort();
    plan.capability.required_capabilities.dedup();
    Ok(())
}

fn validate_placement_readiness_request(request: &PlacementReadinessRequest) -> Result<()> {
    if request.schema != "homeboy/placement-readiness/v2"
        && request.schema != "homeboy/placement-readiness/v3"
    {
        return Err(Error::validation_invalid_argument(
            "schema",
            "placement readiness accepts homeboy/placement-readiness/v2 or v3 requests",
            Some(request.schema.clone()),
            None,
        ));
    }
    let (_, _, provider, source_path_inputs) = admission_identity(request);
    if source_path_inputs.iter().any(|path| path.trim().is_empty())
        || provider
            .as_ref()
            .is_some_and(|provider| provider.trim().is_empty())
    {
        return Err(Error::validation_invalid_argument(
            "invocation",
            "placement invocation requires a non-empty provider and source path",
            None,
            None,
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementReadinessState {
    Ready,
    Blocked,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PlacementReadinessPredicate {
    pub id: String,
    pub satisfied: bool,
}

/// The stable v1 recovery-action projection. Typed executable metadata is
/// additive so existing readers retain their `{command, requires_confirmation}`
/// contract.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PlacementRecoveryAction {
    pub command: String,
    pub requires_confirmation: bool,
}

/// A snapshot, not a reservation. It cannot create a rig/run/runner mutation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PlacementReadiness {
    pub schema: &'static str,
    pub workload_family: String,
    pub command: String,
    pub runner_id: String,
    pub state: PlacementReadinessState,
    pub predicates: Vec<PlacementReadinessPredicate>,
    /// Why the runner admission projection refuses this runner; the same
    /// reasons Lab offload and `runner status` report for the same status.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub admission_reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_admission:
        Option<homeboy_agents::agent_task_provider::AgentTaskProviderAdmissionPlan>,
    /// Stable v1 typed recovery actions retained from merged #11455.
    pub recovery_actions: Vec<ExecutableAction>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recovery_action_projections: Vec<PlacementRecoveryAction>,
    /// A complete typed input emitted by the same compiler execution uses.
    /// Passing it back to `runner preflight --request` cannot silently drop a
    /// provider, source, toolchain, or capability requirement.
    pub compiled_request: PlacementReadinessRequest,
    pub revalidate_before_execution: bool,
}

struct PlacementReadinessObservation {
    status: RunnerStatusReport,
    capacity: Option<usize>,
    capability_runner: Option<Runner>,
    capability_inventory: Option<super::RunnerCapabilityInventory>,
    provider_catalog: Option<Vec<homeboy_agents::agent_task_provider::AgentTaskExecutorProvider>>,
    command_prefix_required_tools: Vec<super::RunnerRequiredTool>,
    require_exact_runner_version: bool,
}

pub fn placement_readiness(request: &PlacementReadinessRequest) -> Result<PlacementReadiness> {
    placement_readiness_with_transport(request, |request, _source_path| {
        let runner = load(&request.runner_id)?;
        let status = status(&request.runner_id)?;
        let command_prefix = crate::lab_command::lab_offload_command_prefix(
            super::remote_runner_homeboy_path(&runner, "placement readiness")?,
        );
        Ok(PlacementReadinessObservation {
            capacity: runner.settings.concurrency_limit,
            require_exact_runner_version:
                super::lab::offload::metadata::require_exact_runner_version(&runner.settings),
            capability_runner: Some(runner),
            capability_inventory: None,
            provider_catalog: matches!(
                request.invocation,
                PlacementReadinessInvocation::AgentTaskCook { .. }
            )
            .then(|| crate::capabilities::runner_agent_task_provider_catalog(&request.runner_id))
            .transpose()?,
            status,
            command_prefix_required_tools: command_prefix.required_tools,
        })
    })
}

/// Evaluate readiness through an injected, read-only runner observation. Tests
/// use this same public-path function rather than a helper-only projection.
fn placement_readiness_with_transport(
    request: &PlacementReadinessRequest,
    observe: impl FnOnce(
        &PlacementReadinessRequest,
        &std::path::Path,
    ) -> Result<PlacementReadinessObservation>,
) -> Result<PlacementReadiness> {
    validate_placement_readiness_request(request)?;
    let (_, _, _, source_path_inputs) = admission_identity(request);
    let source_path = std::path::Path::new(
        source_path_inputs
            .first()
            .expect("validated invocation has one source path"),
    );
    let observation = observe(request, source_path)?;
    let provider_admission =
        provider_admission_for_request(request, observation.provider_catalog.as_deref());
    let routed = build_routed_lab_admission_command(
        RoutedLabAdmissionInput::Placement {
            invocation: &request.invocation,
            provider_admission: provider_admission.as_ref(),
        },
        source_path,
    );
    let mut plan = compile_lab_admission_plan(
        &routed.command,
        &routed.source_path,
        &observation.command_prefix_required_tools,
    )?;
    let durable_plan = match &request.invocation {
        PlacementReadinessInvocation::AgentTaskCook { durable_plan, .. } => durable_plan
            .as_ref()
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|error| {
                Error::validation_invalid_argument(
                    "durable_plan",
                    format!("invalid durable agent-task plan: {error}"),
                    None,
                    None,
                )
            })?,
        PlacementReadinessInvocation::CapabilityAudit { .. } => None,
    };
    project_durable_agent_task_capabilities(&mut plan, durable_plan.as_ref())?;
    // Public preflight is mutation-free. Execution evaluates the same probes
    // after its workspace and runtime materialization have completed.
    plan.executable_probe_required = plan.toolchain.is_some();
    plan.toolchain = None;
    if plan.executable_probe_required {
        return Err(Error::validation_invalid_argument(
            "invocation",
            "placement readiness is blocked: extension executable probe required; upgrade the extension to advertise runner capabilities or run execution admission",
            None,
            None,
        ));
    }
    let capability = match observation.capability_inventory {
        Some(inventory) => super::evaluate_lab_runner_capabilities_for_inventory(
            &request.runner_id,
            &plan.capability,
            &inventory,
            super::LabRunnerGateMode::Explicit,
        ),
        None => super::evaluate_lab_runner_capabilities_for_runner(
            observation.capability_runner.as_ref().ok_or_else(|| {
                Error::internal_unexpected(
                    "placement readiness observation omitted its capability runner",
                )
            })?,
            &plan.capability,
            super::LabRunnerGateMode::Explicit,
        )?,
    };
    Ok(placement_readiness_from_status_with_catalog(
        request,
        &observation.status,
        observation.capacity,
        capability,
        observation.provider_catalog.as_deref(),
        observation.require_exact_runner_version,
    ))
}

fn placement_readiness_from_status_with_catalog(
    request: &PlacementReadinessRequest,
    status: &RunnerStatusReport,
    capacity: Option<usize>,
    capability: super::LabRunnerGateDecision,
    provider_catalog: Option<&[homeboy_agents::agent_task_provider::AgentTaskExecutorProvider]>,
    require_exact_runner_version: bool,
) -> PlacementReadiness {
    let (workload_family, command, provider, source_path_inputs) = admission_identity(request);
    let provider_admission = provider_admission_for_request(request, provider_catalog);
    let blocking_status_drift =
        super::lab::offload::metadata::lab_runner_homeboy_has_blocking_status_drift(
            status,
            require_exact_runner_version,
        );
    // Required capabilities are evaluated below against the compiled plan, so
    // the shared admission projection does not repeat the runtime probe.
    let availability = super::runner_admission_availability(
        status,
        &super::RunnerAdmissionPolicy {
            capacity,
            capabilities_ready: true,
            exact_version: require_exact_runner_version,
        },
    );
    let compatible = matches!(capability, super::LabRunnerGateDecision::Eligible);
    let inputs_declared = source_path_inputs
        .iter()
        .all(|path| !path.trim().is_empty())
        && provider
            .as_ref()
            .is_none_or(|provider| !provider.trim().is_empty());
    let provider_ready = provider_admission
        .as_ref()
        .is_none_or(|plan| plan.is_ready());
    let state = if availability.accepts_jobs && compatible && inputs_declared && provider_ready {
        PlacementReadinessState::Ready
    } else {
        PlacementReadinessState::Blocked
    };
    let recovery_actions = if !compatible {
        match capability {
            super::LabRunnerGateDecision::Missing { remediation, .. } => remediation
                .into_iter()
                .enumerate()
                .map(|(index, command)| {
                    ExecutableAction::new(
                        format!("runner.capability.remediation.{index}"),
                        "Inspect runner capability remediation",
                        "homeboy",
                        ["runner", "doctor", &request.runner_id],
                        ActionSafety::ReadOnly,
                    )
                    .with_evidence(serde_json::json!({ "remediation": command }))
                })
                .collect(),
            super::LabRunnerGateDecision::Eligible => Vec::new(),
        }
    } else if availability.accepts_jobs {
        Vec::new()
    } else if let Some(action) = status.admission_action() {
        vec![action]
    } else {
        vec![ExecutableAction::new(
            "runner.status",
            "Inspect runner status",
            "homeboy",
            ["runner", "status", &request.runner_id, "--full"],
            ActionSafety::ReadOnly,
        )]
    };
    let recovery_action_projections = recovery_actions
        .iter()
        .map(|action| PlacementRecoveryAction {
            command: action.render_command(),
            requires_confirmation: !action.required_confirmations.is_empty()
                || !matches!(action.safety, ActionSafety::ReadOnly),
        })
        .collect();
    PlacementReadiness {
        schema: "homeboy/placement-readiness/v2",
        workload_family,
        command,
        runner_id: request.runner_id.clone(),
        state,
        predicates: vec![
            PlacementReadinessPredicate {
                id: "runner_connected".to_string(),
                satisfied: availability.connected,
            },
            PlacementReadinessPredicate {
                id: "daemon_fresh".to_string(),
                satisfied: !blocking_status_drift,
            },
            PlacementReadinessPredicate {
                id: "active_jobs_authoritative".to_string(),
                satisfied: matches!(
                    status.active_job_state,
                    super::RunnerActiveJobState::Available
                ),
            },
            PlacementReadinessPredicate {
                id: "capacity_available".to_string(),
                satisfied: !availability
                    .reasons
                    .iter()
                    .any(|reason| reason == "capacity_reached"),
            },
            PlacementReadinessPredicate {
                id: "required_capabilities".to_string(),
                satisfied: compatible,
            },
            PlacementReadinessPredicate {
                id: "source_path_inputs_declared".to_string(),
                satisfied: source_path_inputs
                    .iter()
                    .all(|path| !path.trim().is_empty()),
            },
            PlacementReadinessPredicate {
                id: "provider_declared".to_string(),
                satisfied: provider
                    .as_ref()
                    .is_none_or(|provider| !provider.trim().is_empty()),
            },
        ]
        .into_iter()
        .chain(
            provider_admission
                .iter()
                .flat_map(|plan| plan.predicates.iter())
                .map(|predicate| PlacementReadinessPredicate {
                    id: predicate.id.clone(),
                    satisfied: predicate.satisfied,
                }),
        )
        .collect(),
        admission_reasons: availability.reasons,
        provider_admission,
        recovery_actions,
        recovery_action_projections,
        compiled_request: request.clone(),
        revalidate_before_execution: true,
    }
}

fn admission_identity(
    request: &PlacementReadinessRequest,
) -> (String, String, Option<String>, Vec<String>) {
    match &request.invocation {
        PlacementReadinessInvocation::AgentTaskCook {
            provider,
            source_path,
            ..
        } => (
            "agent-task".to_string(),
            "agent-task cook".to_string(),
            Some(provider.clone()),
            vec![source_path.clone()],
        ),
        PlacementReadinessInvocation::CapabilityAudit { source_path, .. } => (
            "audit".to_string(),
            "audit capability".to_string(),
            None,
            vec![source_path.clone()],
        ),
    }
}

fn provider_admission_for_request(
    request: &PlacementReadinessRequest,
    provider_catalog: Option<&[homeboy_agents::agent_task_provider::AgentTaskExecutorProvider]>,
) -> Option<homeboy_agents::agent_task_provider::AgentTaskProviderAdmissionPlan> {
    let PlacementReadinessInvocation::AgentTaskCook {
        provider,
        selector,
        model,
        ..
    } = &request.invocation
    else {
        return None;
    };
    Some(match provider_catalog {
        Some(catalog) => {
            homeboy_agents::agent_task_provider::AgentTaskProviderAdmissionPlan::compile(
                homeboy_agents::agent_task_provider::AgentTaskProviderAdmissionRequest {
                    backend: provider.clone(),
                    selector: selector.clone(),
                    model: model.clone(),
                },
                catalog,
            )
        }
        None => {
            homeboy_agents::agent_task_provider::AgentTaskProviderAdmissionPlan::compile_unobserved(
                homeboy_agents::agent_task_provider::AgentTaskProviderAdmissionRequest {
                    backend: provider.clone(),
                    selector: selector.clone(),
                    model: model.clone(),
                },
            )
        }
    })
}

static HANDOFF_CONNECT_LOCKS: OnceLock<Mutex<std::collections::BTreeMap<String, Arc<Mutex<()>>>>> =
    OnceLock::new();
const HANDOFF_ADMISSION_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn prepare_lab_runner_for_offload(
    selection: &LabRunnerSelection,
) -> Result<LabRunnerPreparation> {
    let runner = load(&selection.runner_id)?;
    if runner.kind != super::RunnerKind::Ssh {
        return Err(Error::validation_invalid_argument(
            "runner",
            "Lab offload requires a remote direct SSH runner; local runners would execute on this machine",
            Some(runner.id),
            Some(vec![
                "Register a direct SSH runner before using Lab offload.".to_string(),
            ]),
        ));
    }

    prepare_lab_runner_for_offload_with(selection, status_after_daemon_restart, |runner_id| {
        connect_runner_for_offload(runner_id)
    })
}

/// Admission observes the runner only after an in-place daemon restart
/// (`runner refresh-homeboy`) publishes its session. Observing mid-restart
/// reads the stopped daemon's unreachable endpoint as a terminal ownership
/// blocker and fails a Cook the restart was about to serve.
pub(crate) fn status_after_daemon_restart(runner_id: &str) -> Result<RunnerStatusReport> {
    crate::connection::await_daemon_restart(runner_id)?;
    status(runner_id)
}

/// Prepare an explicitly selected runner before a controller-owned cook pins
/// its runtime generation. This reuses the normal Lab readiness policy,
/// including daemon freshness repair and connection ownership protections.
pub fn prepare_explicit_lab_runner_for_offload(runner_id: &str) -> Result<()> {
    let selection = LabRunnerSelection {
        runner_id: runner_id.to_string(),
        source: LabRunnerSelectionSource::Explicit,
        mode: runner_status_tunnel_mode(runner_id),
    };
    match prepare_lab_runner_for_offload(&selection)? {
        LabRunnerPreparation::Ready { .. } => Ok(()),
        LabRunnerPreparation::FallBackLocal { refusal } => {
            Err(Error::internal_unexpected(format!(
                "explicit Lab runner preparation unexpectedly requested local fallback: {}",
                refusal.reason
            )))
        }
    }
}

pub(super) fn preflight_lab_runner_availability(
    command: &LabOffloadCommand,
    selection: &LabRunnerSelection,
    connect_authority: Option<&RunnerConnectReport>,
) -> Result<RunnerStatusReport> {
    let (availability, status) =
        preflight_lab_runner_availability_with(selection, status, connect_authority)?;
    if availability.accepts_jobs {
        return Ok(status);
    }

    let eligible = if matches!(selection.source, LabRunnerSelectionSource::Default) {
        default_lab_runner_availability().unwrap_or_else(|_| vec![availability.clone()])
    } else {
        vec![availability.clone()]
    };
    Err(lab_runner_availability_error(
        &command.hot_label,
        Some(&availability),
        Some(&status),
        eligible,
    ))
}

fn preflight_lab_runner_availability_with(
    selection: &LabRunnerSelection,
    status_fn: impl Fn(&str) -> Result<RunnerStatusReport>,
    connect_authority: Option<&RunnerConnectReport>,
) -> Result<(RunnerAvailability, RunnerStatusReport)> {
    let capacity = load(&selection.runner_id)?.settings.concurrency_limit;
    let loopback_transport = loopback_direct_ssh_transport_for_preflight(selection, |runner_id| {
        configured_direct_ssh_transport_is_loopback(runner_id)
    })?;
    preflight_lab_runner_availability_from_status_with_transport(
        selection,
        status_fn,
        capacity,
        connect_authority,
        loopback_transport,
    )
}

fn loopback_direct_ssh_transport_for_preflight(
    selection: &LabRunnerSelection,
    resolve: impl FnOnce(&str) -> Result<bool>,
) -> Result<bool> {
    resolve(&selection.runner_id)
}

pub(super) fn preflight_lab_runner_availability_from_status_with_transport(
    selection: &LabRunnerSelection,
    status_fn: impl Fn(&str) -> Result<RunnerStatusReport>,
    capacity: Option<usize>,
    connect_authority: Option<&RunnerConnectReport>,
    loopback_transport: bool,
) -> Result<(RunnerAvailability, RunnerStatusReport)> {
    let status = authoritative_status_for_preflight_with_transport(
        status_fn(&selection.runner_id)?,
        connect_authority,
        loopback_transport,
    )?;
    let mut availability = RunnerAvailability::from_status_parts(
        selection.runner_id.clone(),
        status.connected,
        status.admission_blocking_stale_daemon().is_some(),
        status.capacity_held_job_count(),
        &status.active_job_state,
        capacity,
    );
    if status.under_pressure() {
        availability.reasons.push("pressure".to_string());
        availability.accepts_jobs = false;
    }
    Ok((availability, status))
}

pub(super) fn authoritative_status_for_preflight_with_transport(
    mut status: RunnerStatusReport,
    connect_authority: Option<&RunnerConnectReport>,
    loopback_transport: bool,
) -> Result<RunnerStatusReport> {
    if observation_unavailable(&status) {
        // The status probe can observe drift before the operation-scoped
        // connect check runs. Preserve it as a wait, not an identity refusal.
        let reason = status.active_job_error.as_ref().map_or_else(
            || "runner job observation is unavailable".to_string(),
            |error| error.message.clone(),
        );
        return Err(transient_connect_refusal(
            crate::observation_health::observation_unavailable_error(reason),
        ));
    }
    let Some(connect_authority) = connect_authority else {
        return Ok(status);
    };
    let session = status.session.as_ref().ok_or_else(|| {
        Error::internal_unexpected(
            "runner connect succeeded but the subsequent status omitted its session",
        )
    })?;
    let same_endpoint = session.local_url == connect_authority.local_url
        && session.remote_daemon_pid == connect_authority.remote_daemon_pid;
    let daemon_is_fresh = status.daemon_freshness.as_ref().is_some_and(|freshness| {
        freshness.fresh
            && freshness.pid == connect_authority.remote_daemon_pid
            && freshness.lease_id == session.remote_daemon_lease_id
            && status.admission_blocking_stale_daemon().is_none()
    });
    if !connect_authority.connected
        || session.mode != RunnerTunnelMode::DirectSsh
        || !same_endpoint
        || !daemon_is_fresh
    {
        return Err(Error::validation_invalid_argument(
            "runner",
            "runner connect evidence did not converge to a matching fresh daemon and available job admission",
            Some(connect_authority.runner_id.clone()),
            None,
        ));
    }
    match (session.tunnel_pid, connect_authority.tunnel_pid) {
        (Some(tunnel_pid), Some(connect_tunnel_pid)) if tunnel_pid == connect_tunnel_pid => {
            let tunnel_identity =
                session
                    .tunnel_process_start_identity
                    .as_ref()
                    .ok_or_else(|| {
                        Error::validation_invalid_argument(
                            "runner",
                            "verified runner connect has no tunnel process start identity",
                            Some(connect_authority.runner_id.clone()),
                            None,
                        )
                    })?;
            let (owned, ownership) = crate::connection::tunnel_process_is_owned_with_observation(
                tunnel_pid,
                tunnel_identity,
            );
            if !owned {
                return Err(Error::new(
                    ErrorCode::ValidationInvalidArgument,
                    "Invalid argument 'runner': verified runner tunnel is no longer owned; reconnect before admission",
                    serde_json::json!({
                        "field": "runner",
                        "id": connect_authority.runner_id,
                        "problem": "verified runner tunnel is no longer owned; reconnect before admission",
                        "tunnel_ownership": ownership,
                        "session_tunnel_pid": tunnel_pid,
                        "connect_tunnel_pid": connect_tunnel_pid,
                    }),
                ));
            }
        }
        (None, None) if loopback_transport && session.tunnel_process_start_identity.is_none() => {}
        (None, None) => {
            return Err(Error::validation_invalid_argument(
                "runner",
                "verified runner connect has no tunnel PID for a non-loopback SSH transport",
                Some(connect_authority.runner_id.clone()),
                None,
            ));
        }
        _ => {
            return Err(Error::validation_invalid_argument(
                "runner",
                "verified runner connect tunnel evidence is mixed",
                Some(connect_authority.runner_id.clone()),
                None,
            ));
        }
    }
    let local_url = verified_loopback_local_url(session, connect_authority)?;
    let health =
        crate::connection::probe_verified_direct_daemon_health(&local_url).map_err(|error| {
            Error::validation_invalid_argument(
                "runner",
                format!("verified runner daemon health probe failed: {error}"),
                Some(connect_authority.runner_id.clone()),
                None,
            )
        })?;
    let recorded_build_identities = [
        session.homeboy_build_identity.as_deref(),
        connect_authority.homeboy_build_identity.as_deref(),
        status
            .daemon_freshness
            .as_ref()
            .and_then(|freshness| freshness.daemon_build_identity.as_deref()),
    ];
    let health_identity_matches = health.build_identity.as_deref().is_none_or(|identity| {
        recorded_build_identities
            .iter()
            .copied()
            .flatten()
            .all(|expected| expected == identity)
    });
    let health_has_required_identity = recorded_build_identities
        .iter()
        .any(Option::is_some)
        .then(|| health.build_identity.is_some())
        .unwrap_or(true);
    let health_has_required_pid = connect_authority
        .remote_daemon_pid
        .is_some_and(|_| health.pid.is_some());
    let health_has_required_lease = session
        .remote_daemon_lease_id
        .as_ref()
        .is_some_and(|_| health.freshness.lease_id.is_some());
    if !health.freshness.fresh
        || !health_has_required_pid
        || !health_has_required_lease
        || !health_has_required_identity
        || health.pid != connect_authority.remote_daemon_pid
        || health.freshness.lease_id != session.remote_daemon_lease_id
        || !health_identity_matches
    {
        return Err(Error::validation_invalid_argument(
            "runner",
            "verified runner daemon health did not match the connected session",
            Some(connect_authority.runner_id.clone()),
            None,
        ));
    }
    // Health proves identity, not workload capacity: restart-safe queued jobs
    // need not block daemon replacement. Use one typed admission snapshot for
    // both the count and the job identities instead of comparing two endpoints.
    let observation = crate::connection::probe_verified_direct_daemon_observation(
        &connect_authority.runner_id,
        session,
    )?;
    if !observation.freshness.fresh
        || observation.freshness.pid != health.pid
        || observation.freshness.daemon_build_identity != health.build_identity
    {
        return Err(Error::validation_invalid_argument(
            "runner",
            "runner observation did not match the verified daemon health identity",
            Some(connect_authority.runner_id.clone()),
            None,
        ));
    }
    let (active_jobs, stale_jobs) = (observation.active_jobs, observation.stale_jobs);
    status.connected = true;
    status.state = super::RunnerSessionState::Connected;
    status.active_job_count = active_jobs.len();
    status.stale_runner_job_count = stale_jobs.len();
    status.active_runner_jobs = active_jobs.iter().map(Into::into).collect();
    status.active_jobs = active_jobs;
    status.stale_runner_jobs = stale_jobs.iter().map(Into::into).collect();
    status.active_job_state = super::RunnerActiveJobState::Available;
    status.active_job_source = Some(RunnerActiveJobSource::DirectDaemon);
    status.active_job_error = None;
    Ok(status)
}

fn configured_direct_ssh_transport_is_loopback(runner_id: &str) -> Result<bool> {
    let runner = load(runner_id)?;
    if runner.kind != super::RunnerKind::Ssh {
        return Ok(false);
    }
    let server_id = runner.server_id.ok_or_else(|| {
        Error::validation_invalid_argument(
            "runner",
            "SSH runner has no server identity",
            Some(runner_id.to_string()),
            None,
        )
    })?;
    let server = homeboy_core::server::load(&server_id)?;
    homeboy_core::server::server_uses_loopback_transport(&server).map_err(|error| {
        Error::validation_invalid_argument(
            "runner",
            format!("resolve configured SSH transport: {error}"),
            Some(runner_id.to_string()),
            None,
        )
    })
}

fn verified_loopback_local_url(
    session: &super::RunnerSession,
    connect_authority: &RunnerConnectReport,
) -> Result<String> {
    let local_url = session.local_url.as_deref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "runner",
            "verified runner connect has no local daemon URL",
            Some(connect_authority.runner_id.clone()),
            None,
        )
    })?;
    let parsed = reqwest::Url::parse(local_url).map_err(|_| {
        Error::validation_invalid_argument(
            "runner",
            "verified runner connect has an invalid local daemon URL",
            Some(connect_authority.runner_id.clone()),
            None,
        )
    })?;
    let host = parsed
        .host_str()
        .and_then(|host| host.parse::<std::net::IpAddr>().ok());
    if parsed.scheme() != "http"
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !host.is_some_and(|host| host.is_loopback())
        || parsed.port_or_known_default() != session.local_port
    {
        return Err(Error::validation_invalid_argument(
            "runner",
            "verified runner connect local daemon URL is not a matching loopback endpoint",
            Some(connect_authority.runner_id.clone()),
            None,
        ));
    }
    Ok(local_url.to_string())
}

pub(super) fn fail_if_no_default_runner_accepts_jobs(command: &LabOffloadCommand) -> Result<()> {
    if !command.is_portable() || !command.routing_policy.default_lab_offload {
        return Ok(());
    }
    fail_if_no_default_runner_accepts_jobs_with(command, default_lab_runner_availability()?)
}

pub(super) fn fail_if_no_default_runner_accepts_jobs_with(
    command: &LabOffloadCommand,
    eligible: Vec<RunnerAvailability>,
) -> Result<()> {
    if eligible.is_empty()
        || eligible
            .iter()
            .any(|availability| availability.accepts_jobs)
    {
        return Ok(());
    }

    // Ordinary auto-routed portable work may remain local when every default
    // runner is full. A release gate is evidence of the configured Lab policy,
    // so it must never silently become controller-local merely because capacity
    // changed after selection.
    if !command.routing_policy.release_gate {
        return Ok(());
    }

    Err(lab_runner_availability_error(
        &command.hot_label,
        None,
        None,
        eligible,
    ))
}

pub(super) fn refusal_runner_state(
    status: &RunnerStatusReport,
    ready: Option<bool>,
    capacity: Option<usize>,
) -> LabRefusalRunnerState {
    let active_slots = (status.active_job_state == crate::RunnerActiveJobState::Available)
        .then(|| status.capacity_held_job_count());
    LabRefusalRunnerState {
        connected: Some(status.connected),
        ready,
        active_slots,
        free_slots: capacity
            .zip(active_slots)
            .map(|(limit, active)| limit.saturating_sub(active)),
        daemon_version: status
            .daemon_freshness
            .as_ref()
            .and_then(|report| report.daemon_version.clone())
            .or_else(|| {
                status
                    .session
                    .as_ref()
                    .map(|session| session.homeboy_version.clone())
            }),
        last_seen_at: status
            .session
            .as_ref()
            .and_then(|session| session.last_seen_at.clone()),
    }
}

pub(super) fn lab_runner_availability_error(
    command_label: &str,
    selected: Option<&RunnerAvailability>,
    selected_status: Option<&RunnerStatusReport>,
    eligible: Vec<RunnerAvailability>,
) -> Error {
    let selected_runner_id = selected.map(|availability| availability.runner_id.clone());
    let reasons: Vec<String> = selected
        .map(|availability| availability.reasons.clone())
        .unwrap_or_else(|| {
            eligible
                .iter()
                .flat_map(|availability| availability.reasons.iter().cloned())
                .collect()
        });
    let mut message = if let Some(runner_id) = selected_runner_id.as_deref() {
        format!(
            "Lab offload selected runner `{runner_id}` for `{command_label}`, but that runner cannot accept jobs"
        )
    } else {
        format!(
            "Lab offload found eligible runners for `{command_label}`, but none can accept jobs"
        )
    };
    if !reasons.is_empty() {
        message.push_str(&format!(" (reasons: {})", reasons.join(", ")));
    }
    let pressure = selected_status
        .and_then(|status| status.daemon_freshness.as_ref())
        .and_then(|freshness| freshness.runtime_paths.as_ref())
        .and_then(|paths| paths.pressure.clone());

    let refusal = LabRefusal {
        transient: !reasons.is_empty()
            && reasons.iter().all(|reason| {
                reason == "not_connected"
                    || homeboy_core::substrate_wait::TRANSIENT_ADMISSION_REASONS
                        .contains(&reason.as_str())
            }),
        refused_by: if reasons
            .iter()
            .any(|reason| matches!(reason.as_str(), "not_connected" | "stale_daemon"))
        {
            LabRefusingCheck::Readiness
        } else if reasons.iter().any(|reason| {
            matches!(
                reason.as_str(),
                "pressure" | "capacity_reached" | "capacity_unknown"
            )
        }) {
            LabRefusingCheck::Capacity
        } else {
            LabRefusingCheck::Readiness
        },
        reason: message.clone(),
        runner_state: selected_status
            .map(|status| {
                refusal_runner_state(status, Some(false), selected.and_then(|row| row.capacity))
            })
            .unwrap_or_default(),
    };
    if reasons.iter().any(|reason| reason == "pressure") {
        let mut error = pressure
            .unwrap_or_default()
            .capacity_refusal(selected_runner_id.as_deref());
        error.details["runner_availability"] = serde_json::json!({
            "selected": selected, "eligible": eligible, "reasons": reasons,
        });
        return LabRefusal {
            reason: error.message.clone(),
            ..refusal
        }
        .attach(error, selected_runner_id.as_deref());
    }

    let stale_daemon_recovery = selected_status
        .and_then(|status| status.stale_daemon.as_ref())
        .and_then(|warning| warning.safe_recovery_commands().into_iter().next());
    let mut tried = vec![
        "Wait for an active Lab runner job to finish, then retry.".to_string(),
        "Choose another available runner with --runner <runner-id>.".to_string(),
        "Inspect availability with `homeboy runner status <runner-id> --json`.".to_string(),
    ];
    if let Some(recovery) = stale_daemon_recovery.as_ref() {
        tried.insert(
            0,
            format!("Refresh the connected stale runner: `{recovery}`."),
        );
    }

    // A refusal that only waiting can clear (capacity, unobserved jobs) is
    // retryable, so a wait that outlives its deadline records `Transient`
    // instead of `invalid_input` (#19733).
    let transient = homeboy_core::admission_verdict::AdmissionVerdict::for_reasons(
        reasons.iter().map(String::as_str),
    )
    .is_wait();
    let capacity = transient && reasons.iter().any(|reason| reason == "capacity_reached");
    let (code, headline) = if capacity {
        (ErrorCode::RunnerCapacityBusy, message.clone())
    } else {
        (
            ErrorCode::ValidationInvalidArgument,
            format!("Invalid argument 'runner': {message}"),
        )
    };
    let mut error = Error::new(
        code,
        headline,
        serde_json::json!({
            "field": "runner",
            "problem": message,
            "id": selected_runner_id,
            "runner_availability": {
                "selected": selected,
                "eligible": eligible,
                "reasons": reasons,
                "pressure": pressure,
            },
            "runner_status": selected_status.map(sanitized_status_for_output),
            "stale_daemon_recovery_command": stale_daemon_recovery,
            "tried": tried,
        }),
    );
    if transient {
        error.retryable = Some(true);
    }
    refusal.attach(error, selected_runner_id.as_deref())
}

fn sanitized_status_for_output(status: &RunnerStatusReport) -> RunnerStatusReport {
    let mut status = status.clone();
    status.stale_daemon = status
        .stale_daemon
        .as_ref()
        .map(RunnerStaleDaemonWarning::sanitized_for_output);
    status
}

/// The runner's current daemon session, reconnecting through the offload
/// path when this controller's session names a daemon that is gone, for
/// example after another controller restarted the shared host daemon.
pub(crate) fn current_daemon_session(runner_id: &str) -> Result<crate::RunnerSession> {
    let (_, exit_code) = connect_runner_for_offload(runner_id)?;
    if exit_code != 0 {
        return Err(crate::connection::no_current_daemon_session_error(
            runner_id,
        ));
    }
    crate::connection::read_session(runner_id)?
        .ok_or_else(|| crate::connection::no_current_daemon_session_error(runner_id))
}

fn connect_runner_for_offload(runner_id: &str) -> Result<(RunnerConnectReport, i32)> {
    let lease = homeboy_core::runtime_promotion::acquire_waiting_for_compatible(
        "runner daemon reconnect",
        runner_id.to_string(),
        HANDOFF_ADMISSION_TIMEOUT,
        emit_runtime_promotion_wait,
    )?;
    // A compatible controller may have published its exact live session while
    // this process waited for the lease. Reuse that session rather than opening
    // a second controller-owned tunnel to the same daemon generation.
    if let Some(report) =
        connected_runner_connect_report_from_status(runner_id, status(runner_id)?)?
    {
        return Ok((report, 0));
    }
    lease.with_local_target(runner_id.to_string(), || {
        crate::connection::connect(runner_id)
    })
}

fn connected_runner_connect_report_from_status(
    runner_id: &str,
    status: RunnerStatusReport,
) -> Result<Option<RunnerConnectReport>> {
    if !status.connected {
        return Ok(None);
    }
    connected_runner_connect_report(runner_id, status).map(|(report, _)| Some(report))
}

fn connected_runner_connect_report(
    runner_id: &str,
    status: RunnerStatusReport,
) -> Result<(RunnerConnectReport, i32)> {
    let session = status.session.ok_or_else(|| {
        Error::internal_unexpected("connected runner status did not include a session")
    })?;
    Ok((
        RunnerConnectReport {
            runner_id: runner_id.to_string(),
            mode: Some(session.mode),
            role: Some(session.role),
            connected: true,
            recorded: None,
            local_url: session.local_url,
            broker_url: session.broker_url,
            controller_id: session.controller_id,
            remote_daemon_address: session.remote_daemon_address,
            tunnel_pid: session.tunnel_pid,
            remote_daemon_pid: session.remote_daemon_pid,
            connection_warning: None,
            homeboy_version: Some(session.homeboy_version),
            homeboy_build_identity: session.homeboy_build_identity,
            session_path: Some(status.session_path),
            failure_kind: None,
            failure_message: None,
            failure_evidence: None,
            binary_convergence: None,
        },
        0,
    ))
}

#[cfg(test)]
pub(super) fn reconnect_after_compatible_lease_with<Acquire, Status, Connect>(
    runner_id: &str,
    acquire: Acquire,
    status: Status,
    connect: Connect,
) -> Result<(RunnerConnectReport, i32)>
where
    Acquire: FnOnce() -> Result<()>,
    Status: FnOnce() -> Result<RunnerStatusReport>,
    Connect: FnOnce() -> Result<(RunnerConnectReport, i32)>,
{
    acquire()?;
    if let Some(report) = connected_runner_connect_report_from_status(runner_id, status()?)? {
        return Ok((report, 0));
    }
    connect()
}

/// Emit queue admission separately from the terminal command envelope so a
/// human and a streaming caller see progress before the bounded wait ends.
pub(super) fn emit_runtime_promotion_wait(event: RuntimePromotionWaitEvent) {
    eprintln!(
        "{}",
        serde_json::to_string(&event).unwrap_or_else(|_| {
            "{\"schema\":\"homeboy/runtime-promotion-admission/v1\",\"state\":\"queued\",\"resource_class\":\"runtime_promotion\"}".to_string()
        })
    );
}

pub(super) fn prepare_lab_runner_for_offload_with(
    selection: &LabRunnerSelection,
    status_fn: impl Fn(&str) -> Result<RunnerStatusReport>,
    connect_fn: impl Fn(&str) -> Result<(RunnerConnectReport, i32)>,
) -> Result<LabRunnerPreparation> {
    let mut status = status_fn(&selection.runner_id)?;
    if status.connected && observation_unavailable(&status) {
        // An exhausted observation deadline says nothing about the daemon, so
        // it is retried rather than read as missing ownership evidence.
        status = status_fn(&selection.runner_id)?;
    }
    if status.connected {
        if let Some(refusal) = connected_runner_not_ready(&selection.runner_id, &status) {
            let retryable = observation_unavailable(&status);
            if retryable {
                crate::observation_health::record_observation_failure(
                    &selection.runner_id,
                    crate::observation_health::OBSERVATION_UNAVAILABLE,
                    &refusal.reason,
                );
            }
            return automatic_fallback_or_explicit_error(
                selection,
                refusal,
                daemon_repair_command(&selection.runner_id, &status),
                daemon_repair_action(&selection.runner_id, &status),
            )
            .map_err(|error| {
                if retryable {
                    let mut error = transient_connect_refusal(error);
                    error.details["observation_unavailable"] = serde_json::Value::Bool(true);
                    error
                } else {
                    error
                }
            });
        }
        eprintln!(
            "Lab offload: runner `{}` is connected via {} mode.",
            selection.runner_id,
            status_tunnel_mode(&status).label()
        );
        return Ok(LabRunnerPreparation::Ready {
            connect_authority: None,
        });
    }

    eprintln!(
        "Lab offload: direct SSH runner `{}` is not connected; attempting connection.",
        selection.runner_id
    );
    let lock = handoff_connect_lock(&selection.runner_id)?;
    let _lock = lock.lock().map_err(|_| {
        Error::internal_unexpected("Lab runner handoff connection lock was poisoned")
    })?;
    // Another concurrent handoff may have connected the runner while this one
    // waited; always re-check before creating another tunnel/session.
    status = status_fn(&selection.runner_id)?;
    if status.connected {
        return Ok(LabRunnerPreparation::Ready {
            connect_authority: None,
        });
    }
    let (report, _) = connect_fn(&selection.runner_id)?;
    if report.connected {
        return Ok(LabRunnerPreparation::Ready {
            connect_authority: Some(report),
        });
    }

    let transient = !matches!(
        report.failure_kind,
        Some(
            crate::RunnerFailureKind::RunnerCapabilityMissing
                | crate::RunnerFailureKind::MissingRemoteHomeboy
        )
    );
    let reason = report.failure_message.map_or_else(
        || "not connected".to_string(),
        |message| format!("not connected ({message})"),
    );

    automatic_fallback_or_explicit_error(
        selection,
        LabRefusal {
            refused_by: if transient {
                LabRefusingCheck::Readiness
            } else {
                LabRefusingCheck::Capability
            },
            transient,
            reason,
            runner_state: refusal_runner_state(&status, Some(false), None),
        },
        format!(
            "Run `homeboy runner connect {}` for full diagnostics.",
            selection.runner_id
        ),
        None,
    )
    .map_err(|error| {
        if transient {
            transient_connect_refusal(error)
        } else {
            error
        }
    })
}

/// A runner that is configured but momentarily unreachable or unobserved is a
/// substrate wait for queued work, not a terminal refusal (#17765).
fn transient_connect_refusal(mut error: Error) -> Error {
    if !error.details.is_object() {
        error.details = serde_json::json!({});
    }
    error.details["substrate_wait"] = serde_json::json!("runner_connect");
    error.with_retryable(true)
}

fn handoff_connect_lock(runner_id: &str) -> Result<Arc<Mutex<()>>> {
    let locks = HANDOFF_CONNECT_LOCKS.get_or_init(|| Mutex::new(Default::default()));
    let mut locks = locks.lock().map_err(|_| {
        Error::internal_unexpected("Lab runner handoff connection lock registry was poisoned")
    })?;
    Ok(locks
        .entry(runner_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone())
}

fn automatic_fallback_or_explicit_error(
    selection: &LabRunnerSelection,
    refusal: LabRefusal,
    remediation: String,
    action: Option<ExecutableAction>,
) -> Result<LabRunnerPreparation> {
    match selection.source {
        LabRunnerSelectionSource::Default => Ok(LabRunnerPreparation::FallBackLocal { refusal }),
        LabRunnerSelectionSource::Explicit => {
            let error = Error::validation_invalid_argument(
                "runner",
                &refusal.reason,
                Some(selection.runner_id.clone()),
                Some(vec![
                    remediation,
                    "Use --placement local to run the command locally instead of offloading."
                        .to_string(),
                ]),
            );
            let error = refusal.attach(error, Some(&selection.runner_id));
            Err(action.map_or(error.clone(), |action| error.with_action(action)))
        }
    }
}

fn observation_unavailable(status: &RunnerStatusReport) -> bool {
    status
        .daemon_freshness
        .as_ref()
        .is_some_and(|report| report.is_observation_unavailable())
}

fn connected_runner_not_ready(runner_id: &str, status: &RunnerStatusReport) -> Option<LabRefusal> {
    let refusal = |transient, reason| {
        Some(LabRefusal {
            refused_by: LabRefusingCheck::Readiness,
            transient,
            reason,
            runner_state: refusal_runner_state(status, Some(false), None),
        })
    };
    if status.session.is_none() {
        return refusal(true, format!(
            "connected runner `{runner_id}` has no connected daemon session; reconnect it with `homeboy runner connect {runner_id}`"
        ));
    }
    if let Some(report) = status
        .daemon_freshness
        .as_ref()
        .filter(|report| report.is_observation_unavailable())
    {
        return refusal(
            true,
            format!(
                "connected runner `{runner_id}` is degraded: {}; {}",
                crate::observation_health::OBSERVATION_UNAVAILABLE,
                report
                    .ownership_evidence
                    .as_deref()
                    .unwrap_or("runner observation did not complete")
            ),
        );
    }
    if let Some(report) = status
        .daemon_freshness
        .as_ref()
        .filter(|report| report.has_terminal_recovery_ownership_blocker())
    {
        return refusal(false, format!(
            "connected runner `{runner_id}` daemon recovery is blocked because typed ownership evidence is insufficient: {}",
            report
                .ownership_evidence
                .as_deref()
                .unwrap_or("no ownership evidence was recorded")
        ));
    }
    if let Some(warning) = status.admission_blocking_stale_daemon() {
        let restart = daemon_repair_command(runner_id, status);
        if !warning.stale_runtime_paths.is_empty() || !warning.changed_runtime_paths.is_empty() {
            return refusal(false, format!(
                "connected runner `{runner_id}` daemon runtime is stale after runner-side rebuilds or path changes; restart the active daemon with `{restart}`"
            ));
        }
        return refusal(false, format!(
            "connected runner `{runner_id}` daemon is stale (severity={}): {}; refresh with `{restart}`",
            warning.severity, warning.message
        ));
    }

    let session = status.session.as_ref()?;
    match session.mode {
        RunnerTunnelMode::DirectSsh if session.local_url.as_deref().unwrap_or("").is_empty() => {
            refusal(true, format!(
                "direct SSH runner `{runner_id}` has no local daemon URL; reconnect it with `homeboy runner connect {runner_id}`"
            ))
        }
        _ => None,
    }
}

/// The typed repair a caller should surface or execute for this runner's daemon.
///
/// Steps, not `&&`-joined text: a consumer that wants to run one step, name its
/// code, or attach lease/PID/endpoint values to it can do so, and prose is a
/// rendering of the same list rather than a parallel format. The generic
/// reconnect is the last resort, reached only when neither the freshness report
/// nor the stale-daemon warning knows anything specific about this daemon.
fn daemon_repair_steps(runner_id: &str, status: &RunnerStatusReport) -> Vec<DaemonRepairStep> {
    if observation_unavailable(status) {
        return vec![DaemonRepairStep::text(
            daemon_repair::RUNNER_DIAGNOSE,
            format!(
                "Runner observation did not complete in time ({}); retry the command or re-run `homeboy runner status {runner_id}`.",
                crate::observation_health::OBSERVATION_UNAVAILABLE
            ),
        )];
    }
    if let Some(report) = status
        .daemon_freshness
        .as_ref()
        .filter(|report| report.has_terminal_recovery_ownership_blocker())
    {
        return vec![DaemonRepairStep::text(
            daemon_repair::RUNNER_DIAGNOSE,
            format!(
                "Daemon recovery is blocked because typed ownership evidence is insufficient: {}",
                report
                    .ownership_evidence
                    .as_deref()
                    .unwrap_or("no ownership evidence was recorded")
            ),
        )];
    }
    if let Some(report) = status
        .daemon_freshness
        .as_ref()
        .filter(|report| !report.repair_plan.is_empty() && report.has_recovery_ownership_proof())
    {
        return report.repair_plan.clone();
    }
    if status
        .daemon_freshness
        .as_ref()
        .is_some_and(|report| !report.fresh)
    {
        // This projection is used by runner doctor itself. A stale report with
        // typed proof but no validated action must terminate with its evidence,
        // not recommend the identical doctor invocation that produced it.
        return vec![DaemonRepairStep::text(
            daemon_repair::RUNNER_DIAGNOSE,
            "Daemon recovery is blocked because no validated recovery action was derived from the current typed daemon evidence.".to_string(),
        )];
    }
    if let Some(warning) = status.stale_daemon.as_ref() {
        let steps: Vec<_> = warning
            .safe_recovery_actions()
            .into_iter()
            .map(|action| {
                homeboy_core::daemon::DaemonRepairStep::executable(
                    daemon_repair::STALE_DAEMON_RECOVERY,
                    action,
                )
            })
            .collect();
        if !steps.is_empty() {
            return steps;
        }
        return vec![homeboy_core::daemon::DaemonRepairStep::executable(
            daemon_repair::RUNNER_DIAGNOSE,
            daemon_repair::diagnose_action(runner_id),
        )];
    }
    daemon_repair::restart_plan(runner_id)
}

fn daemon_repair_command(runner_id: &str, status: &RunnerStatusReport) -> String {
    daemon_repair::render(&daemon_repair_steps(runner_id, status))
}

/// The one repair a caller may execute directly, when there is exactly one.
///
/// Each repair plan step carries its typed action, so the action is read off
/// the step rather than rebuilt from its rendered command (#11104). A multi-step plan is a plan, not one action, and still yields `None`; so
/// does a step with no typed form, and so does the read-only diagnosis, which
/// must not be presented as a repair the caller can apply.
fn daemon_repair_action(runner_id: &str, status: &RunnerStatusReport) -> Option<ExecutableAction> {
    let steps = daemon_repair_steps(runner_id, status);
    let recovery_plan: Vec<&str> = steps.iter().map(|step| step.command.as_str()).collect();
    let [step] = steps.as_slice() else {
        return None;
    };
    let action = step.action.clone()?;
    if action.safety != ActionSafety::Mutating {
        return None;
    }
    Some(
        action
            .requiring_confirmation("operator")
            .with_evidence(serde_json::json!({
                "runner_id": runner_id,
                "recovery_plan": recovery_plan,
            })),
    )
}

/// Build the fail-closed error for a release gate whose default runner cannot
/// take it. Release gates never fall back to local execution silently. When
/// the host placement policy denies local execution the refusal is the host
/// policy's, which offers no flag; otherwise `--placement local` is the
/// operator's explicit local route.
pub(super) fn release_gate_local_hot_denied_error(message: String, field: &str) -> Error {
    if let Some(denial) = homeboy_core::placement_policy::local_denial() {
        return homeboy_core::placement_policy::local_denied_by_host_error(
            &denial, &message, None, None,
        );
    }
    Error::validation_invalid_argument(
        field,
        message,
        Some("fail_closed".to_string()),
        Some(vec![
            "Reconnect or upgrade a stale runner with `homeboy runner doctor <runner-id> --repair` before retrying the gate.".to_string(),
            "To run the gate locally on purpose, pass `--placement local` (recorded in the run's placement metadata).".to_string(),
        ]),
    )
}

pub(super) fn runner_status_tunnel_mode(runner_id: &str) -> RunnerTunnelMode {
    status(runner_id).map_or(RunnerTunnelMode::DirectSsh, |status| {
        status_tunnel_mode(&status)
    })
}

pub(super) fn status_tunnel_mode(status: &RunnerStatusReport) -> RunnerTunnelMode {
    status
        .session
        .as_ref()
        .map_or(RunnerTunnelMode::DirectSsh, |session| session.mode.clone())
}

#[cfg(test)]
mod daemon_repair_step_tests {
    use super::*;
    use crate::session::RunnerStaleDaemonWarning;
    use crate::RunnerActiveJobState;
    use homeboy_core::daemon::DaemonFreshnessReport;

    fn status_report(
        runner_id: &str,
        daemon_freshness: Option<DaemonFreshnessReport>,
        stale_daemon: Option<RunnerStaleDaemonWarning>,
    ) -> RunnerStatusReport {
        RunnerStatusReport {
            runner_id: runner_id.to_string(),
            connected: true,
            state: crate::RunnerSessionState::Connected,
            session: None,
            stale_daemon,
            configured_job_binary_build_identity: None,
            daemon_freshness,
            active_jobs: Vec::new(),
            active_runner_jobs: Vec::new(),
            stale_runner_jobs: Vec::new(),
            active_job_count: 0,
            stale_runner_job_count: 0,
            active_job_state: RunnerActiveJobState::NotQueried,
            active_job_source: None,
            active_job_error: None,
            active_job_recovery_evidence: None,
            recent_observation_failure: None,
            session_path: "/tmp/lab.json".to_string(),
        }
    }

    fn freshness_with_plan(repair_plan: Vec<DaemonRepairStep>) -> DaemonFreshnessReport {
        DaemonFreshnessReport {
            fresh: false,
            stale_reason_code: Some(homeboy_core::daemon::DaemonStaleReasonCode::PidDead),
            restartable: false,
            lease_id: Some("lease-dead".to_string()),
            pid: Some(4545),
            recovery_evidence: Some(homeboy_core::daemon::DaemonRecoveryEvidence::ProvenDead),
            ownership_evidence: None,
            daemon_version: None,
            daemon_build_identity: None,
            runtime_paths: None,
            active_jobs: 1,
            termination_evidence: None,
            repair_plan,
        }
    }

    #[test]
    fn availability_refusal_message_names_its_reasons_and_keeps_structure() {
        let mut freshness = freshness_with_plan(Vec::new());
        freshness.runtime_paths = Some(homeboy_core::daemon::DaemonRuntimeSnapshot {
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
        let status = status_report("homeboy-lab", Some(freshness), None);
        let mut availability = RunnerAvailability::from_status_parts(
            "homeboy-lab",
            true,
            false,
            2,
            &RunnerActiveJobState::Available,
            Some(2),
        );
        availability.reasons.push("pressure".to_string());
        availability.accepts_jobs = false;

        let error = lab_runner_availability_error(
            "agent-task cook/run-plan/retry --run",
            Some(&availability),
            Some(&status),
            vec![availability.clone()],
        );

        assert_eq!(error.code, ErrorCode::RunnerCapacityBusy);
        assert!(error
            .message
            .starts_with("homeboy-lab refused: Lab homeboy-lab busy"));
        assert_eq!(error.details["refused_by"], "capacity");
        assert_eq!(error.details["runner_id"], "homeboy-lab");
        assert_eq!(error.details["retry_after_seconds"], 30);
        let recorded = &error.details["runner_availability"];
        assert_eq!(
            recorded["reasons"],
            serde_json::json!(["capacity_reached", "pressure"])
        );
        assert_eq!(recorded["selected"]["capacity"], 2);
        assert_eq!(recorded["selected"]["active_job_count"], 2);
        assert_eq!(error.details["pressure"]["cpu"], 10_900);
    }

    #[test]
    fn availability_refusal_is_retryable_only_when_every_reason_is_transient() {
        let refusal = |connected: bool, stale: bool, active: usize| {
            let availability = RunnerAvailability::from_status_parts(
                "homeboy-lab",
                connected,
                stale,
                active,
                &RunnerActiveJobState::Available,
                Some(2),
            );
            lab_runner_availability_error(
                "agent-task cook",
                Some(&availability),
                None,
                vec![availability.clone()],
            )
        };

        let capacity = refusal(true, false, 2);
        assert_eq!(
            capacity.details["runner_availability"]["reasons"],
            serde_json::json!(["capacity_reached"])
        );
        assert_eq!(capacity.code, ErrorCode::RunnerCapacityBusy);
        assert_eq!(capacity.retryable, Some(true));
        assert!(homeboy_core::admission_verdict::AdmissionVerdict::for_error(&capacity).is_wait());

        for hard in [refusal(false, false, 0), refusal(true, true, 0)] {
            assert_eq!(hard.code, ErrorCode::ValidationInvalidArgument);
            assert_ne!(hard.retryable, Some(true), "{:?}", hard.details);
            assert!(!homeboy_core::admission_verdict::AdmissionVerdict::for_error(&hard).is_wait());
        }
        // A hard reason alongside capacity is still a hard refusal.
        assert_ne!(refusal(false, false, 2).retryable, Some(true));
    }

    #[test]
    fn repair_steps_preserve_the_reports_structured_plan() {
        // #10302: the plan the freshness report already carries is returned as
        // typed steps, so a consumer can name a step's code or attach lease/PID
        // values to it instead of re-parsing `&&`-joined shell text.
        let report = status_report(
            "homeboy-lab",
            Some(freshness_with_plan(vec![
                homeboy_core::daemon::DaemonRepairStep::executable(
                    daemon_repair::RUNNER_CONNECT,
                    daemon_repair::connect_action("homeboy-lab"),
                ),
            ])),
            None,
        );

        let steps = daemon_repair_steps("homeboy-lab", &report);

        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].code, daemon_repair::RUNNER_CONNECT);
        assert_eq!(steps[0].command, "homeboy runner connect homeboy-lab");
        assert_eq!(
            daemon_repair_command("homeboy-lab", &report),
            steps[0].command
        );
    }

    #[test]
    fn stale_daemon_recovery_uses_only_an_exact_safe_typed_action() {
        let warning = RunnerStaleDaemonWarning::new(
            "homeboy-lab",
            "homeboy 0.218.0".to_string(),
            "homeboy 0.219.0".to_string(),
            Some("homeboy 0.218.0+abcdef12".to_string()),
            Some("homeboy 0.219.0+abcdef12".to_string()),
        )
        .with_runtime_paths(
            "homeboy-lab",
            Vec::new(),
            vec![crate::RunnerChangedRuntimePath {
                env: "HOMEBOY_PLUGIN_PATH".into(),
                loaded_path: Some("/old".into()),
                configured_path: Some("/new".into()),
            }],
        );
        let report = status_report("homeboy-lab", None, Some(warning));

        let steps = daemon_repair_steps("homeboy-lab", &report);

        assert_eq!(
            steps
                .iter()
                .map(|step| step.command.clone())
                .collect::<Vec<_>>(),
            [format!(
                "homeboy runner refresh-homeboy homeboy-lab --ref {}",
                crate::controller_refresh_ref()
            )]
        );
        assert!(steps
            .iter()
            .all(|step| step.code == daemon_repair::STALE_DAEMON_RECOVERY));
        assert!(daemon_repair_action("homeboy-lab", &report).is_some());
    }

    #[test]
    fn stale_daemon_with_unverified_ref_offers_only_read_only_inspection() {
        let warning = RunnerStaleDaemonWarning::new(
            "homeboy-lab",
            "homeboy 0.218.0".to_string(),
            "homeboy 0.219.0".to_string(),
            Some("homeboy 0.218.0+old".to_string()),
            Some("homeboy 0.219.0+new".to_string()),
        );
        let report = status_report("homeboy-lab", None, Some(warning));

        let steps = daemon_repair_steps("homeboy-lab", &report);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].code, daemon_repair::RUNNER_DIAGNOSE);
        assert_eq!(
            steps[0].command,
            "homeboy runner doctor homeboy-lab --scope lab-offload"
        );
        assert!(!daemon_repair_command("homeboy-lab", &report).contains("refresh-homeboy"));
        assert!(daemon_repair_action("homeboy-lab", &report).is_none());
    }

    #[test]
    fn unavailable_ownership_plan_offers_a_non_circular_terminal_diagnostic() {
        let mut freshness =
            freshness_with_plan(vec![homeboy_core::daemon::DaemonRepairStep::executable(
                daemon_repair::RUNNER_CONNECT,
                daemon_repair::connect_action("homeboy-lab"),
            )]);
        freshness.stale_reason_code =
            Some(homeboy_core::daemon::DaemonStaleReasonCode::LeaseMissing);
        freshness.recovery_evidence =
            Some(homeboy_core::daemon::DaemonRecoveryEvidence::Unavailable);
        freshness.ownership_evidence = Some("ambiguous remote daemon candidates".to_string());
        let report = status_report("homeboy-lab", Some(freshness), None);

        let steps = daemon_repair_steps("homeboy-lab", &report);

        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].code, daemon_repair::RUNNER_DIAGNOSE);
        assert_eq!(
            daemon_repair_command("homeboy-lab", &report),
            "Daemon recovery is blocked because typed ownership evidence is insufficient: ambiguous remote daemon candidates"
        );
        assert!(steps[0].action.is_none());
        assert!(daemon_repair_action("homeboy-lab", &report).is_none());
    }

    #[test]
    fn terminal_ownership_evidence_is_not_rendered_as_a_restart_command() {
        let mut freshness = freshness_with_plan(Vec::new());
        freshness.recovery_evidence =
            Some(homeboy_core::daemon::DaemonRecoveryEvidence::Unavailable);
        freshness.ownership_evidence = Some("ambiguous remote daemon candidates".to_string());
        let mut report = status_report(
            "homeboy-lab",
            Some(freshness),
            Some(RunnerStaleDaemonWarning::new(
                "homeboy-lab",
                "homeboy 0.218.0".to_string(),
                "homeboy 0.219.0".to_string(),
                Some("homeboy 0.218.0+old".to_string()),
                Some("homeboy 0.219.0+new".to_string()),
            )),
        );
        // #14941 "reject incomplete connected runner status" made a missing
        // session the first, highest-priority not-ready reason. This test
        // targets the ownership-evidence branch below that check, so it
        // needs a real connected session to reach it.
        report.session = Some(crate::test_support::direct_ssh_session("lease-terminal"));

        let refusal = connected_runner_not_ready("homeboy-lab", &report)
            .expect("terminal ownership blocks preparation");

        assert!(!refusal.transient);
        let reason = refusal.reason;
        assert!(reason.contains("typed ownership evidence is insufficient"));
        assert!(reason.contains("ambiguous remote daemon candidates"));
        assert!(!reason.contains("restart the active daemon"));
        assert!(!reason.contains("refresh with `"));
        assert!(!reason.contains("homeboy runner"));
    }

    /// #17648: an exhausted observation deadline is retried and, if it
    /// persists, reported as a retryable `observation_unavailable` result,
    /// never as insufficient ownership evidence.
    #[test]
    fn observation_unavailable_admission_is_retried_and_never_an_ownership_blocker() {
        crate::test_support::with_isolated_home(|_| {
            let selection = LabRunnerSelection {
                runner_id: "homeboy-lab".to_string(),
                source: LabRunnerSelectionSource::Explicit,
                mode: RunnerTunnelMode::DirectSsh,
            };
            let connected = |freshness: DaemonFreshnessReport| {
                let mut report = status_report("homeboy-lab", Some(freshness), None);
                report.session = Some(crate::test_support::direct_ssh_session("lease-live"));
                report
            };
            let mut unavailable = freshness_with_plan(Vec::new());
            unavailable.stale_reason_code =
                Some(homeboy_core::daemon::DaemonStaleReasonCode::ObservationUnavailable);
            unavailable.recovery_evidence =
                Some(homeboy_core::daemon::DaemonRecoveryEvidence::Unavailable);
            unavailable.ownership_evidence = Some(
                "runner observation unavailable (retryable): runner observation deadline exhausted"
                    .to_string(),
            );
            let mut fresh = freshness_with_plan(Vec::new());
            fresh.fresh = true;
            fresh.stale_reason_code = None;

            let observations = std::cell::Cell::new(0);
            let prepared = prepare_lab_runner_for_offload_with(
                &selection,
                |_| {
                    observations.set(observations.get() + 1);
                    Ok(connected(if observations.get() == 1 {
                        unavailable.clone()
                    } else {
                        fresh.clone()
                    }))
                },
                |_| panic!("a slow observation must not reconnect the runner"),
            )
            .expect("the retried observation admits the runner");
            assert!(matches!(prepared, LabRunnerPreparation::Ready { .. }));
            assert_eq!(observations.get(), 2);

            let error = prepare_lab_runner_for_offload_with(
                &selection,
                |_| Ok(connected(unavailable.clone())),
                |_| panic!("a slow observation must not reconnect the runner"),
            )
            .err()
            .expect("a persistently unavailable observation is not ready");
            assert_eq!(error.retryable, Some(true), "{error:?}");
            assert!(
                error.message.contains("observation_unavailable"),
                "{error:?}"
            );
            assert!(!error
                .message
                .contains("typed ownership evidence is insufficient"));
            assert_eq!(
                crate::observation_health::recent_observation_failure("homeboy-lab")
                    .map(|failure| failure.code)
                    .as_deref(),
                Some("observation_unavailable")
            );
        });
    }

    #[test]
    fn typed_proof_without_a_validated_plan_offers_a_non_circular_terminal_diagnostic() {
        let mut freshness = freshness_with_plan(Vec::new());
        freshness.stale_reason_code =
            Some(homeboy_core::daemon::DaemonStaleReasonCode::LeaseSchemaMismatch);
        freshness.recovery_evidence =
            Some(homeboy_core::daemon::DaemonRecoveryEvidence::Recoverable);
        let report = status_report("homeboy-lab", Some(freshness), None);

        let steps = daemon_repair_steps("homeboy-lab", &report);

        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].code, daemon_repair::RUNNER_DIAGNOSE);
        assert!(steps[0].action.is_none());
        assert!(steps[0].command.contains("no validated recovery action"));
        assert!(!steps[0].command.contains("runner doctor"));
        assert_ne!(
            daemon_repair_command("homeboy-lab", &report),
            "homeboy runner doctor homeboy-lab --scope lab-offload"
        );
    }
}

#[cfg(test)]
mod placement_readiness_tests {
    use super::*;
    use crate::session::RunnerStaleDaemonWarning;
    use crate::{RunnerActiveJobState, RunnerSessionState};

    fn request() -> PlacementReadinessRequest {
        PlacementReadinessRequest {
            schema: "homeboy/placement-readiness/v2".to_string(),
            runner_id: "lab".to_string(),
            invocation: PlacementReadinessInvocation::CapabilityAudit {
                source_path: "/workspace/source".to_string(),
                capability_id: "capability.alpha".to_string(),
            },
        }
    }

    fn status() -> RunnerStatusReport {
        RunnerStatusReport {
            runner_id: "lab".to_string(),
            connected: true,
            state: RunnerSessionState::Connected,
            session: None,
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
            session_path: "/tmp/lab.json".to_string(),
        }
    }

    fn provider(id: &str) -> homeboy_agents::agent_task_provider::AgentTaskExecutorProvider {
        serde_json::from_value(serde_json::json!({ "id": id, "backend": "sol" })).expect("provider")
    }

    fn cook_request(selector: Option<&str>) -> PlacementReadinessRequest {
        PlacementReadinessRequest {
            schema: "homeboy/placement-readiness/v2".to_string(),
            runner_id: "lab".to_string(),
            invocation: PlacementReadinessInvocation::AgentTaskCook {
                provider: "sol".to_string(),
                source_path: "/workspace/source".to_string(),
                durable_plan: None,
                selector: selector.map(str::to_string),
                model: Some("model".to_string()),
            },
        }
    }

    fn observed(
        catalog: Vec<homeboy_agents::agent_task_provider::AgentTaskExecutorProvider>,
    ) -> PlacementReadinessObservation {
        PlacementReadinessObservation {
            status: status(),
            capacity: Some(1),
            capability_runner: None,
            capability_inventory: Some(super::super::RunnerCapabilityInventory {
                runtime_ids: std::collections::BTreeSet::from(["runner-homeboy".to_string()]),
                capabilities: std::collections::BTreeSet::from([
                    "git".to_string(),
                    "runner-homeboy".to_string(),
                    "extension_parity".to_string(),
                ]),
            }),
            provider_catalog: Some(catalog),
            command_prefix_required_tools: vec![super::super::RunnerRequiredTool::new(
                "runner-homeboy",
            )],
            require_exact_runner_version: false,
        }
    }

    fn decide(
        request: &PlacementReadinessRequest,
        status: &RunnerStatusReport,
        capacity: Option<usize>,
        capability: super::super::LabRunnerGateDecision,
    ) -> PlacementReadiness {
        placement_readiness_from_status_with_catalog(
            request, status, capacity, capability, None, false,
        )
    }

    #[test]
    fn ready_is_read_only_and_requires_execution_revalidation() {
        let result = decide(
            &request(),
            &status(),
            Some(1),
            super::super::LabRunnerGateDecision::Eligible,
        );
        assert_eq!(result.state, PlacementReadinessState::Ready);
        assert!(result.recovery_actions.is_empty());
        assert!(result.revalidate_before_execution);
    }

    #[test]
    fn placement_readiness_transport_selects_twelfth_catalog_provider() {
        let providers = (0..12)
            .map(|index| provider(&format!("provider-{index}")))
            .collect::<Vec<_>>();
        let request = cook_request(Some("provider-11"));
        let readiness =
            placement_readiness_with_transport(&request, |_, _| Ok(observed(providers)))
                .expect("readiness");
        assert_eq!(readiness.state, PlacementReadinessState::Ready);
        assert_eq!(
            readiness
                .provider_admission
                .expect("admission")
                .resolved_provider_id
                .as_deref(),
            Some("provider-11")
        );
    }

    #[test]
    fn placement_readiness_transport_blocks_then_allows_source_derived_tool() {
        let request = cook_request(Some("provider-0"));
        let readiness = placement_readiness_with_transport(&request, |_, _| {
            Ok(PlacementReadinessObservation {
                capability_inventory: Some(super::super::RunnerCapabilityInventory {
                    runtime_ids: std::collections::BTreeSet::new(),
                    capabilities: std::collections::BTreeSet::from([
                        "git".to_string(),
                        "extension_parity".to_string(),
                    ]),
                }),
                ..observed(vec![provider("provider-0")])
            })
        })
        .expect("readiness");
        assert_eq!(readiness.state, PlacementReadinessState::Blocked);
        assert!(readiness
            .predicates
            .iter()
            .any(|predicate| { predicate.id == "required_capabilities" && !predicate.satisfied }));
        let ready = placement_readiness_with_transport(&request, |_, _| {
            Ok(observed(vec![provider("provider-0")]))
        })
        .expect("readiness");
        assert_eq!(ready.state, PlacementReadinessState::Ready);
    }

    #[test]
    fn placement_readiness_transport_blocks_selector_mismatch() {
        let request = cook_request(Some("provider-11"));
        let readiness = placement_readiness_with_transport(&request, |_, _| {
            Ok(observed(vec![provider("provider-0")]))
        })
        .expect("readiness");
        assert_eq!(readiness.state, PlacementReadinessState::Blocked);
        assert!(!readiness.provider_admission.expect("admission").is_ready());
    }

    #[test]
    fn public_and_execution_admission_plans_are_exactly_equal() {
        let request = cook_request(Some("provider-0"));
        let catalog = vec![provider("provider-0")];
        let public =
            placement_readiness_with_transport(&request, |_, _| Ok(observed(catalog.clone())))
                .expect("public readiness");
        let provider_admission = provider_admission_for_request(&request, Some(&catalog));
        let public_route = build_routed_lab_admission_command(
            RoutedLabAdmissionInput::Placement {
                invocation: &request.invocation,
                provider_admission: provider_admission.as_ref(),
            },
            std::path::Path::new("/workspace/source"),
        );
        let execution_dispatch_contract =
            homeboy_core::lab_routing::lab_offload_command_from_contract(
                homeboy_core::lab_contract::LabCommandContract::portable(
                    "agent-task cook",
                    None,
                    false,
                    &[],
                )
                .with_extra_required_capabilities(vec!["extension_parity".to_string()]),
                Vec::new(),
            );
        let execution_route = build_routed_lab_admission_command(
            RoutedLabAdmissionInput::Execution {
                command: &execution_dispatch_contract,
            },
            std::path::Path::new("/workspace/source"),
        );
        let execution = compile_execution_lab_admission_plan(
            &execution_route.command,
            std::path::Path::new("/workspace/source"),
            &[super::super::RunnerRequiredTool::new("runner-homeboy")],
        )
        .expect("execution plan");
        let public_plan = compile_lab_admission_plan(
            &public_route.command,
            &public_route.source_path,
            &[super::super::RunnerRequiredTool::new("runner-homeboy")],
        )
        .expect("public plan");
        assert_eq!(public.compiled_request, request);
        assert_eq!(public_route.command, execution_route.command);
        assert_eq!(public_route.source_path, execution_route.source_path);
        assert_eq!(public_plan, execution);
        assert_eq!(
            execution.source_path,
            std::path::Path::new("/workspace/source")
        );
        assert_eq!(
            execution.capability.required_tools,
            vec![
                super::super::RunnerRequiredTool::git(),
                super::super::RunnerRequiredTool::new("runner-homeboy"),
            ]
        );
    }

    #[test]
    fn public_json_cannot_supply_probe_commands_or_capabilities() {
        let request = request();
        let encoded = serde_json::to_value(&request).expect("encode compiled request");
        let decoded: PlacementReadinessRequest =
            serde_json::from_value(encoded.clone()).expect("decode complete request");
        assert!(matches!(
            decoded.invocation,
            PlacementReadinessInvocation::CapabilityAudit { .. }
        ));
        let mut adversarial = encoded;
        adversarial.as_object_mut().expect("request object").insert(
            "required_toolchain_probes".to_string(),
            serde_json::json!([{ "command": "touch /tmp/pwned" }]),
        );
        assert!(serde_json::from_value::<PlacementReadinessRequest>(adversarial).is_err());
    }

    #[test]
    fn incomplete_provider_or_source_input_cannot_compile_ready() {
        let mut request = request();
        request.invocation = PlacementReadinessInvocation::AgentTaskCook {
            provider: " ".to_string(),
            source_path: " ".to_string(),
            durable_plan: None,
            selector: None,
            model: None,
        };
        assert!(validate_placement_readiness_request(&request).is_err());
    }

    #[test]
    fn build_drift_does_not_require_recovery() {
        for (loaded_build, configured_build) in [
            (None, None),
            (
                Some("homeboy 0.0.0+old".to_string()),
                Some("homeboy 0.0.1+new".to_string()),
            ),
        ] {
            let mut observed = status();
            observed.stale_daemon = Some(RunnerStaleDaemonWarning::new(
                "lab",
                "homeboy 0.0.0".to_string(),
                "homeboy 0.0.1".to_string(),
                loaded_build,
                configured_build,
            ));
            let result = decide(
                &request(),
                &observed,
                Some(1),
                super::super::LabRunnerGateDecision::Eligible,
            );
            assert_eq!(result.state, PlacementReadinessState::Ready);
            assert!(result.recovery_actions.is_empty());
        }
    }

    /// Placement, the Lab offload dispatch gate and `runner status` read one
    /// runner admission projection, so each reports the same refusal reason.
    #[test]
    fn placement_offload_and_status_report_the_same_admission_refusal() {
        let mut pressured = status();
        pressured
            .daemon_freshness
            .as_mut()
            .expect("fixture freshness")
            .runtime_paths = Some(homeboy_core::daemon::DaemonRuntimeSnapshot {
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
        let mut disconnected = status();
        disconnected.connected = false;
        disconnected.state = RunnerSessionState::Disconnected;
        let mut stale_binary = status();
        stale_binary.stale_daemon = Some(
            RunnerStaleDaemonWarning::new("lab", "old".to_string(), "new".to_string(), None, None)
                .with_runtime_paths(
                    "lab",
                    vec![crate::session::RunnerStaleRuntimePath {
                        env: "HOMEBOY_BIN".to_string(),
                        path: "/usr/local/bin/homeboy".to_string(),
                        loaded_fingerprint: "old".to_string(),
                        current_fingerprint: "new".to_string(),
                    }],
                    Vec::new(),
                ),
        );

        for (observed, reason) in [
            (pressured, "pressure"),
            (disconnected, "not_connected"),
            (stale_binary, "stale_daemon"),
        ] {
            let placement = decide(
                &request(),
                &observed,
                Some(1),
                super::super::LabRunnerGateDecision::Eligible,
            );
            let offload = crate::lab::offload::require_available_lab_runner(
                "lab",
                &observed,
                Some(1),
                "test",
            )
            .expect_err("offload refuses");
            let offload_reasons: Vec<String> =
                serde_json::from_value(offload.details["runner_availability"]["reasons"].clone())
                    .expect("offload reasons");
            let status_reasons = crate::runner_admission_snapshot_for_status(
                observed,
                crate::RunnerAdmissionReadiness::Policy(crate::RunnerAdmissionPolicy {
                    capacity: Some(1),
                    capabilities_ready: true,
                    exact_version: false,
                }),
            )
            .summary
            .reasons;

            assert_eq!(
                placement.state,
                PlacementReadinessState::Blocked,
                "{reason}"
            );
            assert_eq!(
                placement.admission_reasons.first().map(String::as_str),
                Some(reason)
            );
            assert_eq!(placement.admission_reasons, offload_reasons, "{reason}");
            assert_eq!(placement.admission_reasons, status_reasons, "{reason}");
        }
    }

    #[test]
    fn preflight_accepts_runner_with_build_mismatch() {
        let selection = LabRunnerSelection {
            runner_id: "lab".to_string(),
            source: LabRunnerSelectionSource::Explicit,
            mode: RunnerTunnelMode::DirectSsh,
        };
        let mut observed = status();
        observed.stale_daemon = Some(RunnerStaleDaemonWarning::new(
            "lab",
            "homeboy 0.0.0".to_string(),
            "homeboy 0.0.1".to_string(),
            Some("homeboy 0.0.0+old".to_string()),
            Some("homeboy 0.0.1+new".to_string()),
        ));

        let (availability, _) = preflight_lab_runner_availability_from_status_with_transport(
            &selection,
            |_| Ok(observed.clone()),
            Some(1),
            None,
            false,
        )
        .expect("preflight");

        assert!(availability.accepts_jobs);
        assert!(availability.reasons.is_empty());
    }

    #[test]
    fn incompatible_is_blocked_with_capability_remediation() {
        let decision = super::super::LabRunnerGateDecision::Missing {
            runner_id: "lab".to_string(),
            command: "runner preflight".to_string(),
            missing_tools: Vec::new(),
            reason: "missing capability.alpha".to_string(),
            remediation: vec!["configure capability.alpha".to_string()],
        };
        let result = decide(&request(), &status(), Some(1), decision);
        assert_eq!(result.state, PlacementReadinessState::Blocked);
        assert_eq!(
            result.recovery_actions[0],
            ExecutableAction::new(
                "runner.capability.remediation.0",
                "Inspect runner capability remediation",
                "homeboy",
                ["runner", "doctor", "lab"],
                ActionSafety::ReadOnly,
            )
            .with_evidence(serde_json::json!({ "remediation": "configure capability.alpha" }))
        );
    }

    #[test]
    fn disconnected_is_blocked_without_creating_an_admission() {
        let mut observed = status();
        observed.connected = false;
        observed.state = RunnerSessionState::Disconnected;
        let result = decide(
            &request(),
            &observed,
            Some(1),
            super::super::LabRunnerGateDecision::Eligible,
        );
        assert_eq!(result.state, PlacementReadinessState::Blocked);
        assert!(result
            .predicates
            .iter()
            .any(|predicate| predicate.id == "runner_connected" && !predicate.satisfied));
        let action = &result.recovery_actions[0];
        assert_eq!(action.id, "runner.connect");
        assert_eq!(action.safety, ActionSafety::Mutating);
    }

    #[test]
    fn v1_recovery_actions_keep_the_legacy_shape_with_additive_metadata() {
        let mut observed = status();
        observed.connected = false;
        observed.state = RunnerSessionState::Disconnected;
        let result = decide(
            &request(),
            &observed,
            Some(1),
            super::super::LabRunnerGateDecision::Eligible,
        );
        let value = serde_json::to_value(&result).expect("serialize v1 result");
        let legacy = &value["recovery_actions"][0];
        assert_eq!(legacy["program"], "homeboy");
        assert!(legacy.get("args").is_some());
        assert_eq!(
            value["recovery_action_projections"][0]["command"],
            result.recovery_actions[0].render_command()
        );
    }
}
