pub use super::agent_task_aggregate::{
    AgentTaskAggregateReport, AgentTaskAggregateSummary, AgentTaskArtifactInventoryItem,
    AgentTaskDecisionRef, AgentTaskMatrixRow, AgentTaskReconciliationDecision,
    AgentTaskReconciliationItem, AgentTaskUsageSummary, AGENT_TASK_AGGREGATE_SCHEMA,
};

mod artifacts;
mod candidate_commit;
mod capabilities;
mod command_policy;
mod cook_baseline;
mod executor;
mod matrix;
mod outcome;
mod policy;
mod request;
mod workspace_evidence;
pub use cook_baseline::{CookTaskBaseline, InitialCandidateBaseline, VerifiedCookBaseline};
pub use workspace_evidence::WorkspaceEvidence;
mod runtime_tools;
mod schema;
mod supervision_policy;

#[cfg(test)]
mod tests;

pub use matrix::expand_agent_task_matrix;
pub use matrix::{
    AgentTaskMatrixAggregate, AgentTaskMatrixAggregateCell, AgentTaskMatrixAxis,
    AgentTaskMatrixCell, AgentTaskMatrixError, AgentTaskMatrixExecutionState, AgentTaskMatrixPlan,
};

pub use artifacts::{
    AgentTaskArtifact, AgentTaskArtifactDeclaration, AgentTaskDiagnostic, AgentTaskEvidenceRef,
    AgentTaskFollowUp, AgentTaskTypedArtifact,
};
pub use candidate_commit::{goal_headline, tracker_issue_title, AgentTaskCandidateCommit};
pub use capabilities::{
    AgentTaskCapabilityEvidence, AgentTaskCapabilityRequirements,
    AGENT_TASK_CAPABILITY_EVIDENCE_SCHEMA, AGENT_TASK_CAPABILITY_REQUIREMENTS_SCHEMA,
};
pub(crate) use command_policy::tokenize_command;
pub use command_policy::{
    AgentCommandDecision, AgentCommandDenial, AgentCommandPolicy, AgentCommandPolicyMode,
    AgentCommandRule, AGENT_COMMAND_POLICY_SCHEMA, COMMAND_DENIAL_REMEDIATION,
    DEFAULT_COMMAND_DENIAL_REASON,
};
pub use executor::{
    AgentTaskAttemptWorkspace, AgentTaskCandidateAdoption, AgentTaskExecutor,
    AgentTaskRuntimeSelection, AgentTaskSourceRef, AgentTaskWorkspace, AgentTaskWorkspaceMode,
};
pub use outcome::{
    AgentTaskCandidate, AgentTaskFailureClassification, AgentTaskOutcome, AgentTaskOutcomeStatus,
    AgentTaskUsage, AgentTaskUsageCompleteness, AgentTaskWorkflowEvidence,
    AgentTaskWorkflowStepEvidence, AgentTaskWorkflowStepStatus, AgentTaskWorkflowStepSuggestion,
    AGENT_TASK_USAGE_METADATA_KEY, HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY,
};
pub use policy::{
    AgentTaskLimits, AgentTaskPolicy, AgentToolExecutionLocation, AgentToolPolicy,
    AgentToolPolicyRule, AgentToolRequest, AgentToolResult, AgentToolResultStatus,
};
pub use request::{
    AgentTaskArtifactsPathProvenance, AgentTaskComponentContract, AgentTaskExecutionHandle,
    AgentTaskExecutionHandleKind, AgentTaskExecutorCapabilities, AgentTaskExecutorRequest,
    AgentTaskOutputDeclaration, AgentTaskOutputEvidenceRelationship, AgentTaskPreparedWorkspace,
    AgentTaskProviderReadinessExhaustion, AgentTaskProviderReadinessRouting, AgentTaskRequest,
    AgentTaskStart,
};
pub use runtime_tools::{
    AgentTaskRuntimeTool, AgentTaskRuntimeToolLifecycle, AgentTaskRuntimeToolReadiness,
    AGENT_TASK_RUNTIME_TOOL_SCHEMA,
};
pub use schema::{
    AGENT_TASK_ARTIFACT_SCHEMA, AGENT_TASK_MATRIX_AGGREGATE_SCHEMA, AGENT_TASK_MATRIX_PLAN_SCHEMA,
    AGENT_TASK_OUTCOME_SCHEMA, AGENT_TASK_REQUEST_SCHEMA, AGENT_TASK_WORKFLOW_SCHEMA,
    AGENT_TOOL_POLICY_SCHEMA, AGENT_TOOL_REQUEST_SCHEMA, AGENT_TOOL_RESULT_SCHEMA,
};
pub use supervision_policy::{
    highest_supervision_action, AgentSupervisionAction, AgentSupervisionBudget,
    AgentSupervisionDecision, AgentSupervisionMetric, AgentSupervisionPolicy,
    AgentSupervisionSample, AGENT_SUPERVISION_POLICY_SCHEMA, DEFAULT_SUPERVISION_REASON,
    SUPERVISION_STOP_REMEDIATION, SUPERVISION_WARNING_REMEDIATION,
};
