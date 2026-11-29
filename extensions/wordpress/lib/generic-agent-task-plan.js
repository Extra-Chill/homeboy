'use strict';

/**
 * Internal dependencies
 */
const {
  agentTaskRequestFromRunnerSpec,
  agentTaskRunnerSpec,
} = require('./agent-task-runner-contract');
const { AGENT_TASK_REQUEST_SCHEMA } = require('./agent-task-provider-contract');

const GENERIC_AGENT_TASK_PLAN_SCHEMA = 'homeboy/agent-task-plan/v1';
const GENERIC_AGENT_TASK_REQUEST_SCHEMA = AGENT_TASK_REQUEST_SCHEMA;
const GENERIC_RUNTIME_EXECUTION_DESCRIPTOR_SCHEMA = 'homeboy/runtime-execution/v1';

function agentTaskPolicyToolPermissions(policy = {}, toolSets = {}) {
  // Read-only behavior is expressed by policy, not workflow names, so every
  // runtime can map its own native and workspace tool families consistently.
  const readOnly = policy && typeof policy === 'object' && !Array.isArray(policy)
    && policy.write === 'none';
  return {
    native: policyToolSet(toolSets.native, readOnly),
    workspace: policyToolSet(toolSets.workspace, readOnly),
  };
}

function policyToolSet(toolSet = {}, readOnly) {
  const readonly = normalizeArray(toolSet.readonly);
  return readOnly ? readonly : uniqueStrings([...readonly, ...normalizeArray(toolSet.readwrite)]);
}

function genericAgentTaskRunnerSpec(options = {}) {
  const config = options.config || options.executor_config;
  return agentTaskRunnerSpec({
    backend: options.backend,
    runtime: options.runtime || options.runtime_id,
    config,
    secret_env: normalizeArray(options.secret_env),
    task_timeout_seconds: options.task_timeout_seconds,
    artifact_declarations: options.artifact_declarations,
    limits: options.limits,
    expected_artifacts: options.expected_artifacts,
  });
}

function genericAgentTaskRequest(options = {}) {
  const taskId = requiredString(options.task_id, 'task_id');
  const runnerRequest = agentTaskRequestFromRunnerSpec({
    runnerSpec: options.runnerSpec || options.runner_spec || genericAgentTaskRunnerSpec(options),
  });

  const sourceRefs = options.sourceRefs || options.source_refs;

  return stripUndefined({
    schema: options.schema || GENERIC_AGENT_TASK_REQUEST_SCHEMA,
    task_id: taskId,
    group_key: options.group_key,
    parent_plan_id: options.parent_plan_id,
    cwd: options.cwd,
    repo: options.repo,
    workspace: options.workspace,
    executor: runnerRequest.executor,
    goal: options.goal,
    instructions: options.instructions,
    inputs: options.inputs,
    source_refs: sourceRefs === undefined ? undefined : normalizeArray(sourceRefs),
    policy: options.policy,
    output_declarations: options.output_declarations,
    limits: runnerRequest.limits,
    artifact_declarations: runnerRequest.artifact_declarations,
    expected_artifacts: runnerRequest.expected_artifacts,
    metadata: options.metadata,
  });
}

function genericAgentTaskPlan(options = {}) {
  const planId = requiredString(options.plan_id, 'plan_id');
  const tasks = normalizeArray(options.tasks);
  if (tasks.length === 0) {
    throw new Error('tasks must contain at least one task request.');
  }
  return stripUndefined({
    schema: options.schema || GENERIC_AGENT_TASK_PLAN_SCHEMA,
    plan_id: planId,
    tasks,
    options: options.options,
    metadata: options.metadata,
  });
}

function normalizeRuntimeExecutionDescriptor(descriptor, runtimeProfile = {}) {
  if (!descriptor || typeof descriptor !== 'object' || Array.isArray(descriptor)) {
    return null;
  }
  if (Object.keys(descriptor).length === 0) {
    return null;
  }
  const kind = descriptor.kind || descriptor.type || inferRuntimeExecutionKind(descriptor);
  const ability = descriptor.ability || abilityForRuntimeExecutionKind(kind, runtimeProfile);
  const input = runtimeExecutionInput(descriptor, kind);
  return stripUndefined({
    schema: descriptor.schema || GENERIC_RUNTIME_EXECUTION_DESCRIPTOR_SCHEMA,
    kind,
    ability,
    input,
    outputs: descriptor.outputs,
    metadata: descriptor.metadata,
  });
}

function inferRuntimeExecutionKind(descriptor) {
  if (descriptor.workflow) {
    return 'workflow';
  }
  return descriptor.bundle || descriptor.source || descriptor.path ? 'bundle' : 'ability';
}

function abilityForRuntimeExecutionKind(kind, runtimeProfile = {}) {
  const contract = runtimeExecutionContract(kind, runtimeProfile);
  const ability = contract?.ability || abilityFromRuntimeExecutionContract(contract, runtimeProfile);
  if (ability) {
    assertRuntimeExecutionContractCapabilities(kind, contract, runtimeProfile);
    return ability;
  }
  if (kind === 'ability') {
    return runtimeProfile.runtime_task_ability;
  }
  throw new Error(`runtime_execution kind ${kind} is not supported by runtime profile ${runtimeProfile.id || '(unknown)'}.`);
}

function abilityFromRuntimeExecutionContract(contract, runtimeProfile = {}) {
  const field = contract?.ability_field;
  if (typeof field !== 'string' || field.trim() === '') {
    return '';
  }
  return runtimeProfile[field] || '';
}

function assertRuntimeExecutionContractCapabilities(kind, contract, runtimeProfile) {
  const requiredCapabilities = normalizeArray(contract.required_capabilities || contract.capabilities);
  if (requiredCapabilities.length === 0) {
    return;
  }
  const capabilities = normalizeArray(runtimeProfile.capabilities || runtimeProfile.provider_capabilities);
  const missing = requiredCapabilities.filter((capability) => !capabilities.includes(capability));
  if (missing.length > 0) {
    throw new Error(`runtime_execution kind ${kind} requires unsupported provider capabilities: ${missing.join(', ')}.`);
  }
}

function runtimeExecutionContract(kind, runtimeProfile = {}) {
  const normalizedKind = String(kind || '').trim();
  if (!normalizedKind) {
    return null;
  }
  const contracts = runtimeProfile.runtime_execution_contracts || {};
  const contract = contracts[normalizedKind];
  if (typeof contract === 'string') {
    return { kind: normalizedKind, ability: contract };
  }
  if (contract && typeof contract === 'object' && !Array.isArray(contract)) {
    return { kind: normalizedKind, ...contract };
  }
  if (normalizedKind === 'bundle' && runtimeProfile.runtime_bundle_ability) {
    return { kind: normalizedKind, ability: runtimeProfile.runtime_bundle_ability };
  }
  if (normalizedKind === 'workflow' && runtimeProfile.runtime_workflow_ability) {
    return { kind: normalizedKind, ability: runtimeProfile.runtime_workflow_ability };
  }
  if (normalizedKind === 'ability' && runtimeProfile.runtime_task_ability) {
    return { kind: normalizedKind, ability: runtimeProfile.runtime_task_ability };
  }
  return null;
}

function runtimeExecutionInput(descriptor, kind) {
  const explicitInput = descriptor.input && typeof descriptor.input === 'object' && !Array.isArray(descriptor.input)
    ? descriptor.input
    : {};
  const bundle = descriptor.bundle && typeof descriptor.bundle === 'object' && !Array.isArray(descriptor.bundle)
    ? descriptor.bundle
    : {};
  const workflow = descriptor.workflow && typeof descriptor.workflow === 'object' && !Array.isArray(descriptor.workflow)
    ? descriptor.workflow
    : descriptor.workflow;
  const source = descriptor.source || descriptor.path || bundle.source || bundle.path || bundle.bundle_path;
  const normalizedBundle = Object.keys(bundle).length > 0 ? bundle : undefined;
  const normalizedWorkflow = workflow && (typeof workflow !== 'object' || Object.keys(workflow).length > 0) ? workflow : undefined;
  return stripUndefined({
    ...(kind === 'bundle' ? {
      source,
      bundle: normalizedBundle,
      workflow: normalizedWorkflow,
    } : {}),
    ...(kind === 'workflow' ? {
      source,
      path: descriptor.path,
      workflow: normalizedWorkflow,
    } : {}),
    ...explicitInput,
  });
}

function normalizeArray(value) {
  return Array.isArray(value) ? value.filter(Boolean) : [];
}

function uniqueStrings(values) {
  return [...new Set(values.filter((value) => typeof value === 'string' && value !== ''))];
}

function requiredString(value, name) {
  if (typeof value !== 'string' || value.trim() === '') {
    throw new Error(`${name} is required.`);
  }
  return value;
}

function stripUndefined(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    return value;
  }
  return Object.fromEntries(
    Object.entries(value).filter(([, entry]) => entry !== undefined)
  );
}

module.exports = {
  GENERIC_AGENT_TASK_PLAN_SCHEMA,
  GENERIC_AGENT_TASK_REQUEST_SCHEMA,
  GENERIC_RUNTIME_EXECUTION_DESCRIPTOR_SCHEMA,
  agentTaskPolicyToolPermissions,
  genericAgentTaskPlan,
  genericAgentTaskRequest,
  genericAgentTaskRunnerSpec,
  normalizeRuntimeExecutionDescriptor,
  runtimeExecutionContract,
};
