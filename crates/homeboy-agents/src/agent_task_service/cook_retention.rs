//! The Cook layer's settlement verdict for terminal-run retention (#20430).
//!
//! Terminal-run retention walks `agent-task-cooks/` after it releases run
//! rows, but only this layer knows what a Cook declares and what keeps it
//! alive, so retention asks here before removing a Cook directory.

use std::path::Path;

use homeboy_core::observation::runs_service::{
    register_cook_retention_provider, CookRetentionProvider,
};
use homeboy_core::Result;

use super::cook_recipe::CookRecipeStore;
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;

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
        // Prefer the installation's own roots so any lock this read takes is
        // the one every writer of these records holds.
        let lifecycle = AgentTaskLifecycleStore::from_environment()
            .ok()
            .filter(|store| store.roots().data() == data_root)
            .unwrap_or_else(|| AgentTaskLifecycleStore::from_data_root(data_root.to_path_buf()));
        cook_settled_in_store(&lifecycle, cook_id)
    }
}

/// Register the Cook settlement verdict with terminal-run retention.
pub fn register_cook_retention() {
    register_cook_retention_provider(Box::new(CookSettlementVerdict));
}
