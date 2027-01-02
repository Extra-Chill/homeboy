#[path = "cli_binary/agent_tool_dispatch.rs"]
mod agent_tool_dispatch;
#[path = "cli_binary/build_cache.rs"]
mod build_cache;
#[path = "cli_binary/control_inside_cook.rs"]
mod control_inside_cook;
#[path = "cli_binary/cook_discovery.rs"]
mod cook_discovery;
#[path = "cli_binary/cook_model_routes.rs"]
mod cook_model_routes;
#[path = "cli_binary/cook_preview_lifecycle.rs"]
mod cook_preview_lifecycle;
#[path = "cli_binary/cook_prompt_stdin.rs"]
mod cook_prompt_stdin;
#[path = "cli_binary/cook_retry_projection_recursion.rs"]
mod cook_retry_projection_recursion;
#[path = "cli_binary/daemon_chaos.rs"]
mod daemon_chaos;
#[path = "cli_binary/daemon_serve_lifecycle.rs"]
mod daemon_serve_lifecycle;
#[path = "cli_binary/deploy_phase_timings.rs"]
mod deploy_phase_timings;
#[path = "cli_binary/extension_action_payload.rs"]
mod extension_action_payload;
#[cfg(unix)]
#[path = "cli_binary/extension_setup_output.rs"]
mod extension_setup_output;
#[path = "cli_binary/fake_pi.rs"]
mod fake_pi;
#[path = "cli_binary/friction.rs"]
mod friction;
#[path = "cli_binary/friction_materialization.rs"]
mod friction_materialization;
#[path = "cli_binary/help_fast_path.rs"]
mod help_fast_path;
#[path = "cli_binary/notification_route_admission.rs"]
mod notification_route_admission;
#[path = "cli_binary/output_dispatch.rs"]
mod output_dispatch;
#[path = "cli_binary/output_errors.rs"]
mod output_errors;
#[path = "cli_binary/product_identity_test.rs"]
mod product_identity_test;
#[path = "cli_binary/recover_preflight.rs"]
mod recover_preflight;
#[path = "cli_binary/repository_cleanliness.rs"]
mod repository_cleanliness;
#[path = "cli_binary/review_batch.rs"]
mod review_batch;
#[path = "cli_binary/review_dirty_preflight.rs"]
mod review_dirty_preflight;
#[path = "cli_binary/review_option_order.rs"]
mod review_option_order;
#[path = "cli_binary/review_workflow_test.rs"]
mod review_workflow_test;
#[path = "cli_binary/rig_local_artifact_registration.rs"]
mod rig_local_artifact_registration;
#[path = "cli_binary/rig_up_source.rs"]
mod rig_up_source;
#[path = "cli_binary/runner_doctor_playwright.rs"]
mod runner_doctor_playwright;
#[path = "cli_binary/runner_job_list.rs"]
mod runner_job_list;
#[path = "cli_binary/runner_refresh_progress.rs"]
mod runner_refresh_progress;
#[path = "cli_binary/runner_set.rs"]
mod runner_set;
#[path = "cli_binary/runs_find.rs"]
mod runs_find;
#[path = "cli_binary/runs_hotspots.rs"]
mod runs_hotspots;
#[path = "cli_binary/runs_list_cook.rs"]
mod runs_list_cook;
#[cfg(unix)]
#[path = "support/submitted_cook.rs"]
mod submitted_cook;
#[path = "cli_binary/unknown_command.rs"]
mod unknown_command;
