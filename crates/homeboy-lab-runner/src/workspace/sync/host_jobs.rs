//! The owner of a workspace in one of this host's Lab roots, read from this
//! host's own daemon job ledger.
//!
//! The controller that dispatched the work keeps its run records elsewhere, so
//! on the host only the job that ran in the workspace can prove it finished.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use homeboy_core::api_jobs::JobLedgerReader;
use homeboy_core::error::Result;
use homeboy_core::resource_lifecycle_index::{
    resource_lifecycle_path_ttl_expired_at, ResourceCleanupPolicy,
};
use homeboy_core::workspace_claim::WorkspaceClaimStore;
use serde::Deserialize;

use super::super::types::RunnerWorkspaceLivenessEvidence;
use super::lab_host_roots::is_lab_host_runner;
use super::{liveness, workspace_run_authority, RunAuthority};
use crate::Runner;

/// What the ledger says about a workspace that records a job or run.
pub(super) enum HostJobs {
    /// Every related job, or the run itself, ended this long ago.
    Terminal { age_seconds: u64 },
    /// Live or unprovable: the workspace stays, for the evidence's reason.
    Held(RunnerWorkspaceLivenessEvidence),
}

/// `None` when the rules for this host's job ledger do not apply: the runner
/// is not one of this host's own roots, or the workspace records no job or run.
pub(super) fn host_jobs(
    runner: &Runner,
    metadata: &serde_json::Value,
    path: &Path,
) -> Option<HostJobs> {
    if !is_lab_host_runner(&runner.id) {
        return None;
    }
    let recorded = |key: &str| {
        metadata[key]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    };
    let (job_id, run_id) = (recorded("job_id"), recorded("run_id"));
    if job_id.is_none() && run_id.is_none() {
        return None;
    }
    let authority = run_id.map(|run_id| workspace_run_authority(runner, metadata, path, run_id));
    let jobs = read(path, job_id, run_id, authority).map(|jobs| match jobs {
        HostJobs::Terminal { age_seconds } => cleanup_policy_hold_reason(metadata, age_seconds)
            .map_or(HostJobs::Terminal { age_seconds }, |reason| {
                HostJobs::Held(liveness("unknown", vec![reason.to_string()]))
            }),
        jobs => jobs,
    });
    Some(jobs.unwrap_or_else(|_| {
        HostJobs::Held(liveness(
            "unknown",
            vec!["runner_job_store_unreadable".to_string()],
        ))
    }))
}

/// A recorded policy can hold a finished workspace; a relative TTL starts
/// when its last job settled.
fn cleanup_policy_hold_reason(
    metadata: &serde_json::Value,
    age_seconds: u64,
) -> Option<&'static str> {
    let lifecycle = &metadata["resource_lifecycle"];
    match ResourceCleanupPolicy::deserialize(lifecycle.get("cleanup_policy")?) {
        Ok(ResourceCleanupPolicy::Preserve) => Some("resource_cleanup_policy_preserve"),
        Ok(ResourceCleanupPolicy::Manual) => Some("resource_cleanup_policy_manual"),
        Ok(ResourceCleanupPolicy::DeleteAfterTtl) => {
            let ttl = lifecycle["ttl"].as_str()?;
            let settled = SystemTime::now() - Duration::from_secs(age_seconds);
            (!resource_lifecycle_path_ttl_expired_at(ttl, settled, chrono::Utc::now()))
                .then_some("resource_ttl_unexpired")
        }
        Ok(ResourceCleanupPolicy::DeleteOnSuccess | ResourceCleanupPolicy::DeleteOnTerminal) => {
            None
        }
        Err(_) => Some("resource_cleanup_policy_invalid"),
    }
}

/// Whether the workspace's last job finished less than `min_age` seconds ago.
/// A long job can finish without touching the checkout's top level, so the
/// directory's own age does not show it.
pub(super) fn settled_within(
    runner: &Runner,
    metadata: &serde_json::Value,
    path: &Path,
    min_age: u64,
) -> bool {
    matches!(
        host_jobs(runner, metadata, path),
        Some(HostJobs::Terminal { age_seconds }) if age_seconds < min_age
    )
}

fn read(
    path: &Path,
    job_id: Option<&str>,
    run_id: Option<&str>,
    authority: Option<RunAuthority>,
) -> Result<HostJobs> {
    let held = |state: &str, reason: String| Ok(HostJobs::Held(liveness(state, vec![reason])));
    let data = homeboy_core::paths::homeboy_data()?;
    let jobs = JobLedgerReader::open(&homeboy_core::paths::observation_db_in_root(&data))?
        .lab_workspace_jobs(path, job_id, run_id)?;
    if let Some(active) = jobs.iter().find(|job| !job.status.is_terminal()) {
        return held("live", format!("active_runner_job:{}", active.job_id));
    }
    if matches!(authority, Some(RunAuthority::Active)) {
        return held("live", "active_run".to_string());
    }
    let recorded_job_found =
        job_id.is_none_or(|id| jobs.iter().any(|job| job.job_id.to_string() == id));
    let Some(settled_at_ms) = jobs
        .iter()
        .map(|job| job.settled_at_ms)
        .max()
        .filter(|_| recorded_job_found)
    else {
        // The job may be compacted; this host's receipt that the run ended
        // still proves it. The directory's own age then stands in.
        if matches!(authority, Some(RunAuthority::Terminal)) {
            let age_seconds = std::fs::symlink_metadata(path)
                .and_then(|entry| entry.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .map_or(0, |age| age.as_secs());
            return Ok(HostJobs::Terminal { age_seconds });
        }
        return held("unknown", "runner_job_unknown".to_string());
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let claims = WorkspaceClaimStore::in_data_root(&data);
    for workspace in jobs.iter().filter_map(|job| job.leased_workspace.as_ref()) {
        if claims.has_live_authority(workspace, now_ms)? {
            return held("live", "active_workspace_claim".to_string());
        }
    }
    Ok(HostJobs::Terminal {
        age_seconds: now_ms.saturating_sub(settled_at_ms) / 1000,
    })
}
