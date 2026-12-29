//! Reuse installed outputs only when both checkouts declare the same keyed install.

use super::provider::{self, DependencyProviderHydrationPlan};
use super::DependencyHydrationPolicy;
use super::{declared_outputs_ready, output_cache, run_with_hydration_deadline};
use crate::component::Component;
use std::path::Path;
use std::time::Instant;

pub(super) fn candidate_plans(
    component: &Component,
    path: &Path,
    policy: &DependencyHydrationPolicy,
    deadline: Instant,
) -> Vec<DependencyProviderHydrationPlan> {
    let mut component = component.clone();
    component.local_path = path.display().to_string();
    // Reusing the candidate is optional. If its plans cannot be resolved,
    // the comparison checkout still goes through ordinary hydration.
    run_with_hydration_deadline(policy, deadline, |control| {
        let providers = provider::resolve_dependency_providers_optional_with_control(
            &component, path, control,
        )?;
        Ok(providers
            .into_iter()
            .flat_map(|provider| {
                provider
                    .hydration_plans(&component, path, control)
                    .unwrap_or_default()
            })
            .collect())
    })
    .ok()
    .flatten()
    .unwrap_or_default()
}

pub(super) fn reuse(
    baseline: &DependencyProviderHydrationPlan,
    candidate: &DependencyProviderHydrationPlan,
) -> bool {
    let source = &candidate.install.cwd;
    if baseline.provider_id != candidate.provider_id
        || baseline.install.argv() != candidate.install.argv()
        || !super::restore_allows_output_copy(baseline.after_restore.as_ref(), &baseline.install)
        || baseline.outputs != candidate.outputs
        || !declared_outputs_ready(source, &baseline.outputs)
    {
        return false;
    }
    let Some(outputs) = output_cache::output_paths(baseline) else {
        return false;
    };
    // Do not copy linked outputs or traverse symlinked parents. Preserve
    // links inside the copied tree (e.g. executable shims).
    if outputs.iter().any(|output| {
        output.ancestors().any(|path| {
            source
                .join(path)
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_symlink())
        })
    }) {
        return false;
    }
    output_cache::key_file_digests(baseline)
        .is_some_and(|keys| output_cache::key_file_digests(candidate) == Some(keys))
        && output_cache::copy_outputs(
            source,
            &baseline.install.cwd,
            &outputs,
            &output_cache::optional_paths(baseline),
        )
}
