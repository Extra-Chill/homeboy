//! One Lab workspace's owner and reclaimability, decided by the same rules the
//! prune scan applies to a page: the retention window, the metadata reason,
//! then owner liveness.

use std::path::Path;
use std::time::SystemTime;

use homeboy_core::error::{Error, Result};
use homeboy_lab_contract::lab::handoff::{
    runner_workspace_metadata_path, RUNNER_ARTIFACT_ROOT_DIR_SUFFIX,
    RUNNER_WORKSPACE_STATE_DIR_SUFFIX,
};

use super::super::types::RunnerWorkspaceClassification;
use crate::{Runner, RunnerKind};

const RECLAIMABLE: &str = "reclaimable";
const RETAINED: &str = "retained";
const UNKNOWN: &str = "unknown";

/// Classify the Lab workspace at `remote_path` on this host.
///
/// A `-homeboy-state` or `-homeboy-artifacts` sibling follows its checkout.
/// `retention_hours` is the cleanup runner minimum age.
pub fn classify_workspace(
    runner_id: &str,
    remote_path: &Path,
    retention_hours: u64,
) -> Result<RunnerWorkspaceClassification> {
    let remote = remote_path.display().to_string();
    let checkout = remote
        .strip_suffix(RUNNER_ARTIFACT_ROOT_DIR_SUFFIX)
        .or_else(|| remote.strip_suffix(RUNNER_WORKSPACE_STATE_DIR_SUFFIX))
        .filter(|checkout| !checkout.is_empty())
        .unwrap_or(&remote)
        .to_string();
    // The liveness rules read local process and run state: classify as a
    // local runner that keeps the configured runner's id for run authority.
    let runner = Runner {
        id: runner_id.to_string(),
        kind: RunnerKind::Local,
        workspace_root: remote_path
            .parent()
            .and_then(Path::parent)
            .map(|root| root.display().to_string()),
        ..crate::builtin_local_runner()
    };
    let metadata = std::fs::read(runner_workspace_metadata_path(&checkout))
        .ok()
        .map(|contents| {
            serde_json::from_slice::<serde_json::Value>(&contents)
                .map_err(|error| Error::internal_json(error.to_string(), Some(checkout.clone())))
        })
        .transpose()?;
    let mut classification = RunnerWorkspaceClassification {
        runner_id: runner_id.to_string(),
        remote_path: remote.clone(),
        owner: super::workspace_owner(metadata.as_ref()),
        state: UNKNOWN,
        reason: String::new(),
        retention_hours,
        age_seconds: None,
        bytes: None,
        inodes: None,
    };
    let Some(age_seconds) = std::fs::symlink_metadata(remote_path)
        .and_then(|entry| entry.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .map(|age| age.as_secs())
    else {
        classification.reason = "workspace_absent".to_string();
        return Ok(classification);
    };
    classification.age_seconds = Some(age_seconds);
    let output = super::execute_local_command_in_dir_with_timeout(
        &super::prune_size_command(&[remote.as_str()]),
        None,
        None,
        super::WORKSPACE_PRUNE_TIMEOUT,
    );
    let size = output
        .success
        .then(|| super::parse_prune_sizes(&output.stdout).remove(&remote))
        .flatten();
    if let Some((bytes, inodes)) = size {
        classification.bytes = bytes;
        classification.inodes = inodes;
    }

    let decided = |state, reason: &str| (state, reason.to_string());
    let (state, reason) = if age_seconds < retention_hours.saturating_mul(3600) {
        decided(RETAINED, "younger_than_min_age")
    } else if let Some(metadata) = metadata.as_ref() {
        match super::prune_candidate_reason_from_decoded_metadata(
            &runner,
            metadata,
            age_seconds,
            Path::new(&checkout),
        ) {
            None => decided(RETAINED, "source_path_present"),
            Some(_)
                if super::host_jobs::settled_within(
                    &runner,
                    metadata,
                    Path::new(&checkout),
                    retention_hours.saturating_mul(3600),
                ) =>
            {
                decided(RETAINED, "younger_than_min_age")
            }
            Some(reason) => {
                let liveness = super::workspace_liveness_with_size_observation(
                    &runner,
                    metadata,
                    Path::new(&checkout),
                    true,
                );
                owner_decision(&liveness, reason)
            }
        }
    } else if Path::new(&checkout).exists() && checkout != remote {
        decided(RETAINED, "owned_by_checkout")
    } else if age_seconds < super::UNOWNED_ENTRY_MIN_AGE_SECONDS {
        decided(RETAINED, "owner_unrecorded_within_unowned_window")
    } else {
        let liveness = super::process_liveness(&runner, remote_path);
        owner_decision(&liveness, super::UNOWNED_ENTRY_EXPIRED_REASON.to_string())
    };
    classification.state = state;
    classification.reason = reason;
    Ok(classification)
}

/// Past retention with a reclaim reason: the owner's liveness decides.
fn owner_decision(
    liveness: &super::RunnerWorkspaceLivenessEvidence,
    reason: String,
) -> (&'static str, String) {
    let observations = liveness.observations.join(",");
    match liveness.state.as_str() {
        "inactive" => (RECLAIMABLE, reason),
        "live" => (RETAINED, format!("owner_live:{observations}")),
        _ => (UNKNOWN, format!("owner_unknown:{observations}")),
    }
}
