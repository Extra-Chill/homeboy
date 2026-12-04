//! `homeboy runs` command surface.
//!
//! The module root wires together the focused submodules:
//! - [`types`] — clap argument/subcommand enums and serializable outputs.
//! - [`dispatch`] — subcommand routing and `RunsArgs` inherent helpers.
//! - [`handlers`] — observation-store reads backing list/show/artifacts.
//! - per-concern submodules (`bench`, `bundle`, `compare`, ...) own the rest.

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod artifact_index_tests;
mod bundle;
#[cfg(test)]
mod bundle_import_tests;
mod common;
mod compare;
pub(crate) mod cook;
mod cook_timing;
#[cfg(test)]
mod corpus_tests;
mod dispatch;
mod distribution;
mod dossier;
mod evidence;
mod findings;
mod friction;
pub(crate) mod gate_output;
mod gate_resources;
mod gh_actions;
mod gh_actions_cache;
mod handlers;
mod hotspots;
mod latest;
mod logs;
pub(crate) mod workflow;
pub(crate) use logs::{logs, RunsLogsArgs};
mod profile;
mod proof;
pub(crate) mod reconcile;
mod refs;
mod remote;
mod remote_artifact;
pub mod report;
mod resources;
#[cfg(test)]
mod tests;
mod types;
mod watch;

pub(super) fn run_contains_scenario(
    run: &homeboy_core::observation::RunRecord,
    scenario_id: &str,
) -> bool {
    run.metadata_json["workload_id"].as_str() == Some(scenario_id)
        || run.metadata_json["case_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(scenario_id)))
}

use super::CmdResult;

// Public command-layer API consumed by routing, raw/json output, rig, and bench.
pub(crate) mod artifact_show;
pub(crate) use dispatch::{global_runner_error, run, run_markdown, RunsMarkdown};
pub use handlers::list_runs;
pub(crate) use types::RunsArtifactShowArgs;
pub use types::{RunsArgs, RunsOutput, HOSTED_BLUEPRINT_VIEWER};
#[cfg(test)]
pub(crate) use watch::poll_once_for_test;

/// Attach a runner artifact from another command surface without exposing the
/// `runs artifact` clap types outside this module.
pub(crate) fn attach_runner_artifact(
    run_id: String,
    runner: String,
    path: String,
    name: String,
) -> homeboy::core::Result<serde_json::Value> {
    let roots = homeboy::core::paths::PathRoots::from_environment()?;
    let store = homeboy::core::observation::ObservationStore::open_initialized_in_roots(&roots)?;
    let (output, _) = remote_artifact::attach(
        &store,
        types::RunsArtifactAttachArgs {
            run_id,
            runner,
            path,
            name,
        },
    )?;
    serde_json::to_value(output)
        .map_err(|error| homeboy::core::Error::internal_json(error.to_string(), None))
}

// Intra-module re-exports so sibling submodules (and the test modules) can
// reference shared items via `super::` without depending on each other's
// internal module paths. `pub(super)` items are re-exported with a private
// `use` (still reachable by descendant submodules) so the re-export never
// widens their visibility.
pub(crate) use common::RunSummary;
#[cfg(test)]
pub(crate) use dossier::runs_dossier_in_store;
pub(crate) use handlers::run_summary;
#[cfg(test)]
pub(crate) use handlers::show_run_in_store;
use homeboy::core::observation::runs_service::require_run;
#[cfg(test)]
pub(crate) use types::RunsArtifactGetArgs;
use types::DEFAULT_LIMIT;
pub(crate) use types::{RunsListArgs, RunsListOutput};

pub(crate) use resources::{cleanup_executor_evidence, ExecutorEvidenceCleanup};

// Test-only helpers consumed by sibling test modules via `super::runs::*` / `super::*`.
#[cfg(test)]
use bundle::{export_runs, import_runs, RunsExportArgs, RunsImportArgs};
#[cfg(test)]
use common::dead_owned_run;
