use homeboy_engine_primitives::shell::shell_arg;
use serde::Serialize;

use super::{RunnerWorkspaceOutput, RunnerWorkspaceSyncMode, RunnerWorkspaceSyncOutput};

/// An allowlisted operator view. Never embed the plan, lease record, or dependency inventory here.
#[derive(Debug, Serialize)]
pub struct WorkspaceSyncSummary {
    variant: &'static str,
    command: &'static str,
    runner_id: String,
    sync_mode: RunnerWorkspaceSyncMode,
    snapshot_identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_commit: Option<String>,
    source_dirty: Option<bool>,
    workspace_cleanliness: String,
    // Git fetches don't report transfer counts. Null is distinct from a snapshot cache hit.
    files_transferred: Option<usize>,
    bytes_transferred: Option<u64>,
    remote_path: String,
    workspace_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    prepared_workspace_lease: Option<String>,
    next_command: String,
    summary: String,
}

pub(super) fn project(output: RunnerWorkspaceSyncOutput, full: bool) -> RunnerWorkspaceOutput {
    if full {
        return RunnerWorkspaceOutput::SyncFull(Box::new(output));
    }

    let transfer = output.materialization_plan.snapshot_transfer.as_ref();
    let files_transferred = transfer.map(|stats| stats.transferred.files);
    let bytes_transferred = transfer.map(|stats| stats.transferred.bytes);
    let next_command = format!(
        "homeboy runner exec {} --cwd {} -- pwd",
        shell_arg(&output.runner_id),
        shell_arg(&output.remote_path),
    );
    let transfer_summary = match (files_transferred, bytes_transferred) {
        (Some(files), Some(bytes)) => format!("{files} files / {bytes} bytes transferred"),
        _ => "transfer counts unavailable".to_string(),
    };
    let dirty = match output.current_workspace.source_dirty {
        Some(true) => "dirty source",
        Some(false) => "clean source",
        None => "source cleanliness unknown",
    };
    let summary = format!(
        "Synced {} to {} ({}, {dirty}; {transfer_summary}).\nRemote path: {}\nLease: {}\nNext: {next_command}",
        output.snapshot_identity,
        output.runner_id,
        output.sync_mode.as_str(),
        output.remote_path,
        output.prepared_workspace_lease.as_deref().unwrap_or(&output.workspace_ref),
    );

    RunnerWorkspaceOutput::Sync(Box::new(WorkspaceSyncSummary {
        variant: output.variant,
        command: output.command,
        runner_id: output.runner_id,
        sync_mode: output.sync_mode,
        snapshot_identity: output.snapshot_identity,
        source_commit: output.current_workspace.source_commit,
        source_dirty: output.current_workspace.source_dirty,
        workspace_cleanliness: output.workspace_cleanliness,
        files_transferred,
        bytes_transferred,
        remote_path: output.remote_path,
        workspace_ref: output.workspace_ref,
        prepared_workspace_lease: output.prepared_workspace_lease,
        next_command,
        summary,
    }))
}

#[cfg(test)]
mod tests;
