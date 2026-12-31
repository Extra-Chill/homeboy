//! `homeboy component deps hydrate`: prepare a checkout's dependencies through
//! the declared hydration pipeline, restoring from the lockfile-keyed output
//! cache when it matches and installing (then saving to the cache) otherwise.
use super::{
    hydrate_declared_dependencies_with_component, provider, resolve_component_path,
    DependencyHydrationOutcome, DependencyHydrationPolicy, DependencyHydrationRoots,
    DependencyHydrationStatus, HydrationCacheStatus,
};
use crate::{Error, Result};
use serde::Serialize;
use std::time::Instant;

/// How one provider's dependencies were made ready.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DependencyHydrateProviderResult {
    /// Outputs were copied from the lockfile-keyed output cache.
    RestoredFromCache,
    /// The provider install ran (and its outputs were saved when cacheable).
    Installed,
    /// The provider reported the existing outputs as current; nothing ran.
    AlreadyReady,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DependencyHydrateProvider {
    pub provider_id: String,
    pub result: DependencyHydrateProviderResult,
    pub reason: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_cache: Option<HydrationCacheStatus>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DependencyHydrateResult {
    pub component_id: String,
    pub component_path: String,
    pub elapsed_ms: u128,
    pub providers: Vec<DependencyHydrateProvider>,
    pub summary: String,
}

/// Hydrate a checkout's declared dependencies. A failed provider is an error.
pub fn hydrate(
    component_id: Option<&str>,
    path_override: Option<&str>,
) -> Result<DependencyHydrateResult> {
    let started = Instant::now();
    let (component, path) = resolve_component_path(component_id, path_override)?;
    // Same actionable "no provider" error as `deps install`.
    provider::resolve_dependency_providers(&component, &path)?;
    let (outcomes, _leases) = hydrate_declared_dependencies_with_component(
        &component,
        &path,
        "component_deps_hydrate",
        ".",
        &DependencyHydrationPolicy::default(),
        &mut DependencyHydrationRoots::default(),
    )?;
    let providers = outcomes
        .iter()
        .map(|outcome| provider_result(&component.id, outcome))
        .collect::<Result<Vec<_>>>()?;
    let elapsed_ms = started.elapsed().as_millis();
    let summary = summary(&component.id, &providers, elapsed_ms);
    Ok(DependencyHydrateResult {
        component_id: component.id,
        component_path: path.display().to_string(),
        elapsed_ms,
        providers,
        summary,
    })
}

pub fn hydrate_value(
    component_id: Option<&str>,
    path_override: Option<&str>,
) -> Result<serde_json::Value> {
    super::serialize_dependency_output(
        hydrate(component_id, path_override)?,
        "serialize deps hydrate",
    )
}

fn provider_result(
    component_id: &str,
    outcome: &DependencyHydrationOutcome,
) -> Result<DependencyHydrateProvider> {
    let result = match (outcome.status, outcome.output_cache) {
        (DependencyHydrationStatus::Failed, _) => {
            return Err(Error::dependency_step_failed(
                "dependency.hydrate",
                component_id,
                outcome.exit_code,
                vec![format!(
                    "provider={} termination={:?} reason={}",
                    outcome.provider_id, outcome.termination, outcome.reason
                )],
                Vec::new(),
                None,
                serde_json::to_value(outcome).ok(),
            ))
        }
        (DependencyHydrationStatus::Reused, Some(HydrationCacheStatus::Hit)) => {
            DependencyHydrateProviderResult::RestoredFromCache
        }
        (DependencyHydrationStatus::Reused, _) => DependencyHydrateProviderResult::AlreadyReady,
        (DependencyHydrationStatus::Succeeded, _) => DependencyHydrateProviderResult::Installed,
    };
    Ok(DependencyHydrateProvider {
        provider_id: outcome.provider_id.clone(),
        result,
        reason: outcome.reason.clone(),
        cwd: outcome.cwd.clone(),
        output_cache: outcome.output_cache,
    })
}

fn summary(
    component_id: &str,
    providers: &[DependencyHydrateProvider],
    elapsed_ms: u128,
) -> String {
    let mut text = format!(
        "Hydrated {component_id} dependencies in {:.1}s",
        elapsed_ms as f64 / 1000.0
    );
    if providers.is_empty() {
        text.push_str("\n  no provider declared an install");
    }
    for provider in providers {
        let result = match provider.result {
            DependencyHydrateProviderResult::RestoredFromCache => "restored from cache",
            DependencyHydrateProviderResult::Installed => "installed",
            DependencyHydrateProviderResult::AlreadyReady => "already ready",
        };
        text.push_str(&format!("\n  {}: {result}", provider.provider_id));
    }
    text
}
