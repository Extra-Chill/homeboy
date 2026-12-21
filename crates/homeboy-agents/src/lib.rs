//! Agent-task subsystem for homeboy.
//!
//! Durable agent-task orchestration, controller loops, dispatch, promotion,
//! finalization, and review. This crate depends on `homeboy-core`; core does
//! not depend on it. Agent tasks can use runners (Lab offload) but do not
//! depend on the runner crate — that orthogonality is enforced by the crate
//! boundary.

pub mod agent_task;
pub mod agent_task_action_result;
pub(crate) mod agent_task_aggregate;
pub mod agent_task_artifacts;
pub mod agent_task_candidate_tree;
pub mod agent_task_config_materialization;
pub mod agent_task_contract;
pub(crate) mod agent_task_cook_loop;
mod agent_task_dependency_paths;
pub mod agent_task_dispatch_plan;
pub mod agent_task_dispatch_service;
pub mod agent_task_executor_evidence;
pub mod agent_task_feedback;
pub mod agent_task_finalization;
pub mod agent_task_gate;
mod agent_task_generated_paths;
pub mod agent_task_lifecycle;
pub mod agent_task_linked_components;
pub mod agent_task_model;
pub mod caller_context;
pub(crate) mod candidate_bundling;
pub mod orchestration;
pub mod recovery_action;
pub(crate) mod shell_heredoc;
// Public so the fanout and controller command adapters can emit wave-terminal
// and controller lifecycle notifications. Cook's own emitters stay internal.
pub mod agent_task_builtin_backend;
pub(crate) mod agent_task_evidence_discovery;
pub mod agent_task_notify;
pub mod agent_task_prerequisites;
mod agent_task_process_containment;
mod agent_task_process_sweep;
pub mod agent_task_promotion;
pub(crate) mod agent_task_prompt_template;
pub mod agent_task_prompts;
pub mod agent_task_provider;
pub mod agent_task_review_dossier;
pub mod agent_task_route_notes;
pub(crate) mod agent_task_runtime_dependency_graph;
pub mod agent_task_schedule;
pub mod agent_task_scheduler;
pub mod agent_task_secrets;
pub mod agent_task_self_review;
pub mod agent_task_service;
pub mod agent_task_source_snapshot;
pub mod agent_task_submission_service;
pub mod agent_task_timeout;
pub mod agent_task_workspace_identity;
pub mod agent_tool_control_plane;
pub mod api_jobs_terminal_recovery;
pub mod controller_scratch;
pub mod execution_provenance;
