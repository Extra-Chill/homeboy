//! The Cook layer's settlement verdict for terminal-run retention (#20430).
//!
//! Only the Cook layer knows which attempts Cook, recovery and publication
//! still own, and when a Cook directory can be removed.

use std::path::Path;
use std::time::Instant;

use homeboy_core::observation::runs_service::{
    register_cook_retention_provider, CookRetentionProvider,
};
use homeboy_core::observation::RunRecord;
use homeboy_core::Result;
use homeboy_lifecycle_contract::RunExecutionState;

use super::cook_recipe::{observe_continuation_state, CookContinuationState, CookRecipeStore};
use super::CookDelivery;
use crate::agent_task_lifecycle::{snapshot_from_run, AgentTaskLifecycleStore};

/// Whether the Cook stored as `cook_id` has settled: its recipe is readable,
/// every attempt it declares is gone from the store, it owns no live run or
/// continuation ([`super::cook::cook_live_run_in_store`]), and no controller
/// holds its driver lock. Anything unreadable keeps the Cook.
pub(crate) fn cook_settled_in_store(
    lifecycle: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<bool> {
    let recipes = CookRecipeStore::for_lifecycle_store(lifecycle);
    let Ok(recipe) = recipes.load_recipe(cook_id) else {
        return Ok(false);
    };
    for attempt in &recipe.attempts {
        if lifecycle.record_exists(&attempt.run_id)? {
            return Ok(false);
        }
    }
    if super::cook::cook_live_run_in_store(lifecycle, cook_id).is_some() {
        return Ok(false);
    }
    Ok(!recipes.cook_driver_held(cook_id)?)
}

struct CookSettlementVerdict;

impl CookRetentionProvider for CookSettlementVerdict {
    fn cook_settled(&self, data_root: &Path, cook_id: &str) -> Result<bool> {
        cook_settled_in_store(&lifecycle_in_root(data_root), cook_id)
    }

    fn retains_run(&self, data_root: &Path, run: &RunRecord, deadline: Instant) -> bool {
        if run.metadata_json.get("agent_task_run").is_none() {
            return false;
        }
        let Ok(record) = snapshot_from_run(run) else {
            return true;
        };
        let state = record.state();
        if !state.is_terminal()
            || matches!(
                state,
                RunExecutionState::CandidateRecoverable | RunExecutionState::Unknown
            )
        {
            return true;
        }
        if let Some(cook_id) = record.metadata.get("cook_id").and_then(|id| id.as_str()) {
            let lifecycle = lifecycle_in_root(data_root);
            let recipes = CookRecipeStore::for_lifecycle_store(&lifecycle);
            if !matches!(
                observe_continuation_state(&record, cook_id),
                Ok(CookContinuationState::Absent
                    | CookContinuationState::Failed
                    | CookContinuationState::Completed)
            ) || !matches!(recipes.cook_driver_held(cook_id), Ok(false))
                || super::cook::cook_live_run_in_store(&lifecycle, cook_id).is_some()
            {
                return true;
            }
        }
        CookDelivery::from_run_metadata(&record.metadata)
            .and_then(|delivery| delivery.pr_url().map(str::to_owned))
            .is_some_and(|pr| !publication_settled(&pr, deadline))
    }
}

fn lifecycle_in_root(data_root: &Path) -> AgentTaskLifecycleStore {
    // Prefer the installation's own roots so locks match the writers' locks.
    AgentTaskLifecycleStore::from_environment()
        .ok()
        .filter(|store| store.roots().data() == data_root)
        .unwrap_or_else(|| AgentTaskLifecycleStore::from_data_root(data_root.to_path_buf()))
}

fn publication_settled(pr: &str, deadline: Instant) -> bool {
    if Instant::now() >= deadline {
        return false;
    }
    // Only a confirmed merge releases an unmerged candidate's evidence.
    // On an unavailable or unknown GitHub response, keep the run.
    super::cook_recovery::published_feedback_pr_url(pr)
        .and_then(|pr| {
            homeboy_core::git::GhClient::for_url(pr)?.output_noninteractive_until(
                &["pr", "view", pr, "--json", "state"],
                deadline,
                16 * 1024,
            )
        })
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<serde_json::Value>(&output.stdout).ok())
        .is_some_and(|value| value["state"].as_str() == Some("MERGED"))
}

/// Register the Cook settlement verdict with terminal-run retention.
pub fn register_cook_retention() {
    register_cook_retention_provider(Box::new(CookSettlementVerdict));
}
