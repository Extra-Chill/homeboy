//! Runner upgrade orchestration, split into focused submodules.
//!
//! Every SSH runner's binary converges through the same decision
//! `runner connect` makes (`connection::binary_convergence`), aimed at the
//! controller the upgrade installed. Only a changed binary is followed by
//! extension sync and service refresh; current binaries are reported as-is.

mod commands;
mod extensions;
mod failure;
mod orchestration;
pub(crate) mod progress;
mod reporting;
mod service_binaries;
mod version;

pub(super) use commands::*;
pub(super) use extensions::*;
pub(super) use failure::*;
pub(super) use orchestration::*;
use reporting::*;
pub(super) use service_binaries::*;
pub(super) use version::*;

use homeboy_core::error::Result;
use homeboy_upgrade::upgrade::{
    ExtensionUpgradeEntry, RunnerCheckEntry, RunnerReleaseAcquisition, RunnerUpgradeEntry,
    RunnerUpgradeProvider,
};

/// The runner layer's `RunnerUpgradeProvider`, delegating to this cluster's
/// upgrade orchestration. Registered with core at startup.
pub struct RunnerUpgrade;

struct RunnerDirectActiveJobs;

impl homeboy_upgrade::upgrade::RunnerDirectActiveJobsProvider for RunnerDirectActiveJobs {
    fn direct_active_job_count(&self, runner_id: &str) -> Option<usize> {
        crate::runner_admission_snapshot(
            runner_id,
            None,
            crate::RunnerAdmissionReadiness::Observation,
        )
        .ok()?
        .summary
        .live_daemon_job_count
    }
}

impl RunnerUpgradeProvider for RunnerUpgrade {
    fn preflight_configured_runners_for_upgrade(
        &self,
        runner_targets: &[String],
        candidate_version: &str,
    ) -> Result<Vec<RunnerUpgradeEntry>> {
        preflight_configured_runners_for_upgrade(runner_targets, candidate_version)
    }

    fn acquire_runner_release(
        &self,
        tag: &str,
        runner_targets: &[String],
    ) -> Result<RunnerReleaseAcquisition> {
        let mut outcome = RunnerReleaseAcquisition::default();
        let runners = if runner_targets.is_empty() {
            implicit_runner_upgrade_targets()?
        } else {
            runner_targets
                .iter()
                .filter_map(|id| match crate::load(id) {
                    Ok(runner) => Some(runner),
                    Err(error) => {
                        outcome.failures.push((id.clone(), error));
                        None
                    }
                })
                .collect()
        };
        std::thread::scope(|scope| {
            let jobs: Vec<_> = runners
                .iter()
                .filter(|runner| runner.kind == crate::RunnerKind::Ssh)
                .filter_map(|runner| {
                    let pin = configured_binary_pin(runner)?;
                    let job = scope.spawn(move || {
                        if runner_binary_is_current(runner, pin, tag) {
                            return Ok(None);
                        }
                        crate::homeboy_refresh::acquire_release_slot(&runner.id, tag).map(Some)
                    });
                    Some((&runner.id, job))
                })
                .collect();
            for (id, job) in jobs {
                match job.join().expect("runner release acquisition panicked") {
                    Ok(Some(prefetched)) => {
                        outcome.prefetched.insert(id.clone(), prefetched);
                    }
                    Ok(None) => (),
                    Err(error) => outcome.failures.push((id.clone(), error)),
                }
            }
        });
        Ok(outcome)
    }

    fn upgrade_configured_runners(
        &self,
        expected_controller_identity: Option<&str>,
        runner_targets: &[String],
        extension_updates: &[ExtensionUpgradeEntry],
        refresh_release_extensions: bool,
        promotion_lease: Option<&homeboy_core::runtime_promotion::RuntimePromotionLease>,
    ) -> Result<(Vec<RunnerUpgradeEntry>, Vec<RunnerUpgradeEntry>)> {
        upgrade_configured_runners(
            expected_controller_identity,
            runner_targets,
            extension_updates,
            refresh_release_extensions,
            promotion_lease,
        )
    }

    fn configured_runner_ids(&self) -> Result<Vec<String>> {
        Ok(crate::list()?.into_iter().map(|runner| runner.id).collect())
    }

    fn check_configured_runners(
        &self,
        runner_targets: &[String],
        target_version: &str,
    ) -> Result<Vec<RunnerCheckEntry>> {
        check_configured_runners(runner_targets, target_version)
    }

    fn host_runner_service_pending_restart(
        &self,
        target_version: &str,
    ) -> Vec<homeboy_upgrade::upgrade::ServiceRestartEntry> {
        service_binaries::host_service_pending_restart(
            &crate::connection::observe_local_service_units(),
            target_version,
        )
    }
}

/// Register this cluster's runner-upgrade provider with core. Called once at
/// startup.
pub fn register() {
    homeboy_upgrade::upgrade::register_runner_upgrade_provider(Box::new(RunnerUpgrade));
    homeboy_upgrade::upgrade::register_runner_convergence_progress(progress::sample);
    homeboy_upgrade::upgrade::register_runner_direct_active_jobs_provider(Box::new(
        RunnerDirectActiveJobs,
    ));
}

#[cfg(test)]
mod tests;
