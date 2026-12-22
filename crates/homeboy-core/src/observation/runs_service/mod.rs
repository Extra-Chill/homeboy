//! Run/artifact observation service.
//!
//! Reusable lookup, enrichment, artifact retrieval, and mirrored-daemon
//! evidence refresh primitives extracted from `src/commands/runs.rs`. The
//! goals here are:
//!
//! * Keep CLI argument parsing and output enum serialization in the
//!   `commands::runs` adapter where it belongs.
//! * Expose run/artifact query and mutation primitives that other
//!   consumers (HTTP API, MCP, future automation) can reuse without
//!   going through the CLI output enum.
//!
//! Behavior here mirrors the previous `commands::runs` helpers byte-for-byte,
//! including the order of side effects (reconcile → refresh evidence → index
//! nested publication artifacts → list artifacts → enrich links). The
//! `commands::runs` callers are thin wrappers that map the returned data
//! into `RunsOutput` variants.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use chrono::{Duration, Utc};
use serde::Serialize;
use serde_json::Value;

use super::{
    ArtifactCleanupCandidateRecord, ArtifactCleanupFilter, ArtifactRecord, ObservationStore,
    RunListFilter, RunRecord, RunStatus, TerminalRunAgePolicy,
};
use crate::artifact_links::{cached_validated_viewer_links, public_artifact_url};
use crate::engine::temp::CleanupSizeTotals;
use crate::execution_contract::EXECUTION_CONTRACT;
use crate::Error;
use crate::Result;
use homeboy_runner_contract::RunnerArtifactRef;

/// Output of a successful artifact byte retrieval (whether the bytes came
/// from a locally-recorded file or from a remote runner).
#[derive(Debug, Clone, Serialize)]
pub struct ArtifactFetchOutcome {
    pub run_id: String,
    pub artifact_id: String,
    pub output_path: PathBuf,
    pub content_type: Option<String>,
    pub size_bytes: Option<i64>,
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<RunnerArtifactRef>,
}

#[derive(Debug, Clone)]
pub struct PersistedArtifactCleanupOptions {
    pub apply: bool,
    pub age_policy: TerminalRunAgePolicy,
    pub run_id: Option<String>,
    pub kind: Option<String>,
    pub artifact_type: Option<String>,
    pub run_kind: Option<String>,
    pub component_id: Option<String>,
    pub limit: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersistedArtifactCleanupOutcome {
    pub dry_run: bool,
    pub artifact_root: PathBuf,
    pub older_than_days: i64,
    #[serde(flatten)]
    pub totals: CleanupSizeTotals,
    pub planned_record_count: usize,
    pub planned_file_count: usize,
    pub planned_directory_count: usize,
    pub removed_record_count: usize,
    pub removed_file_count: usize,
    pub removed_directory_count: usize,
    pub skipped_count: usize,
    pub rows: Vec<PersistedArtifactCleanupRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersistedArtifactCleanupRow {
    pub artifact_id: String,
    pub run_id: String,
    pub run_kind: String,
    pub run_status: String,
    pub component_id: Option<String>,
    pub kind: String,
    #[serde(rename = "type")]
    pub artifact_type: String,
    pub path: String,
    pub created_at: String,
    pub exists: bool,
    pub action: String,
    pub reason: String,
    pub size_bytes: u64,
}

/// Storage classes recognized by [`classify_artifact_storage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactStorage {
    LocalFile,
    Remote,
    PublicUrl,
    MetadataOnly,
    Other,
}

mod artifact_links;
mod artifact_resolve;
mod orphaned_artifact_bytes;
mod persisted_cleanup;
mod reconcile;
mod run_find;
mod run_lookup;
mod runner_downloads;
pub mod runner_evidence;
mod terminal_file_state;
mod terminal_retention;

pub use artifact_links::*;
pub use artifact_resolve::*;
pub use orphaned_artifact_bytes::*;
pub use persisted_cleanup::*;
pub use reconcile::*;
pub use run_find::*;
pub use run_lookup::*;
pub use runner_downloads::*;
pub use runner_evidence::with_runner_evidence;
pub use runner_evidence::{
    has_runner_evidence_provider, mirrored_runner_job_identities,
    register_runner_evidence_provider, RemoteArtifactDownloadInfo, RunnerConnectionInfo,
    RunnerEvidenceProvider, StaleRunnerJobInfo,
};
pub(crate) use terminal_file_state::ended_run_dispositions;
pub use terminal_file_state::{
    register_cook_retention_provider, CookRetentionProvider, CookRetentionWalk,
    TerminalRunFileStateSummary,
};
pub use terminal_retention::*;

#[cfg(test)]
mod tests;
