//! Which Lab workspaces on this host a daemon job ran in.
//!
//! Compaction and workspace retention read the same answer: a terminal job
//! stays in the ledger while its workspace exists, because retention may
//! reclaim that workspace only on this record.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use super::{sql_store, JobLedgerReader, StoredJob};
use crate::api_jobs::JobStatus;
use crate::error::Result;
use crate::workspace_claim::WorkspaceIdentity;

const LAB_WORKSPACES_DIR: &str = "_lab_workspaces";

/// One daemon job tied to a Lab workspace.
#[derive(Debug, Clone)]
pub struct LabWorkspaceJob {
    pub job_id: Uuid,
    pub status: JobStatus,
    /// When a terminal job finished; the last update of any other job.
    pub settled_at_ms: u64,
    /// Logical workspace whose owner lease the job was admitted under.
    pub leased_workspace: Option<WorkspaceIdentity>,
}

/// `<root>/_lab_workspaces/<workspace>` for a path at or below a workspace.
fn lab_workspace_of(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    let mut root = PathBuf::new();
    for component in components.by_ref() {
        root.push(component);
        if component.as_os_str() == LAB_WORKSPACES_DIR {
            return root
                .is_absolute()
                .then(|| components.next().map(|workspace| root.join(workspace)))
                .flatten();
        }
    }
    None
}

impl StoredJob {
    /// Lab workspaces on this host the job ran in. Only a daemon-local child
    /// runs here; other jobs may name paths of another host.
    fn lab_workspaces(&self) -> BTreeSet<PathBuf> {
        let Some(local) = &self.local_runner else {
            return BTreeSet::new();
        };
        let snapshot = self.job.source_snapshot.as_ref();
        [
            local.cwd.as_deref(),
            snapshot.and_then(|snapshot| snapshot.remote_path.as_deref()),
        ]
        .into_iter()
        .flatten()
        .filter_map(|path| lab_workspace_of(Path::new(path)))
        .collect()
    }

    /// Whether a workspace this job ran in is still on disk.
    pub(in crate::api_jobs) fn has_lab_workspace_on_disk(&self) -> bool {
        self.lab_workspaces().iter().any(|path| path.exists())
    }
}

impl JobLedgerReader {
    /// Workspace roots (the parents of `_lab_workspaces`) this host's daemon
    /// jobs ran in.
    pub fn lab_workspace_roots(&self) -> Result<BTreeSet<PathBuf>> {
        let Some(connection) = self.connection.as_ref() else {
            return Ok(BTreeSet::new());
        };
        Ok(
            sql_store::read_local_jobs_naming(connection, &self.path, &[LAB_WORKSPACES_DIR])?
                .iter()
                .flat_map(StoredJob::lab_workspaces)
                .filter_map(|workspace| Some(workspace.parent()?.parent()?.to_path_buf()))
                .collect(),
        )
    }

    /// Daemon jobs that ran in `workspace`, or that are the job or belong to
    /// the run its state file records.
    pub fn lab_workspace_jobs(
        &self,
        workspace: &Path,
        job_id: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<Vec<LabWorkspaceJob>> {
        let Some(connection) = self.connection.as_ref() else {
            return Ok(Vec::new());
        };
        let text = workspace.to_string_lossy();
        let needles = [Some(text.as_ref()), job_id, run_id]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        Ok(
            sql_store::read_local_jobs_naming(connection, &self.path, &needles)?
                .into_iter()
                .filter_map(|stored| {
                    let local = stored.local_runner.as_ref()?;
                    let recorded_run = local
                        .lifecycle
                        .as_ref()
                        .and_then(|lifecycle| lifecycle.durable_run_id.as_deref());
                    let related = job_id == Some(stored.job.id.to_string().as_str())
                        || (run_id.is_some() && recorded_run == run_id)
                        || stored.lab_workspaces().contains(workspace);
                    related.then(|| LabWorkspaceJob {
                        job_id: stored.job.id,
                        status: stored.job.status,
                        settled_at_ms: stored
                            .job
                            .finished_at_ms
                            .unwrap_or(stored.job.updated_at_ms),
                        leased_workspace: local
                            .workspace_owner_lease
                            .as_ref()
                            .map(|lease| lease.workspace.clone()),
                    })
                })
                .collect(),
        )
    }
}
