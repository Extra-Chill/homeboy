use std::path::PathBuf;

use rusqlite::Connection;
use serde::Serialize;

use crate::paths::PathRoots;

mod artifacts;
mod control_plane_actions;
mod control_plane_events;
mod cook_scheduler_migration;
pub mod coordination;
mod declared_triggers;
pub use declared_triggers::undeclared_triggers;
mod findings;
mod helpers;
mod interventions;
#[cfg(test)]
mod interventions_tests;
pub mod run_exchange;
mod run_payload_migration;
pub use interventions::record_intervention;
mod invocations;
pub use invocations::Invocation;
pub mod metadata_payloads;
mod runs;
mod schema;
mod work_intents;
mod write_health;

use super::context::RunContext;
pub use super::context::{
    LAB_OFFLOAD_METADATA_ENV, PREVIEW_METADATA_ENV, PREVIEW_PUBLIC_URL_ENV,
    SOURCE_SNAPSHOT_METADATA_ENV,
};
use super::records::{
    ArtifactCleanupCandidateRecord, ArtifactCleanupFilter, ArtifactRecord, FindingListFilter,
    FindingRecord, MissionCursor, MissionPage, MissionRecord, NewFindingRecord, NewRunRecord,
    NewTraceRunRecord, NewTraceSpanRecord, RunCursor, RunListFilter, RunPage, RunRecord, RunStatus,
    TraceRunRecord, TraceSpanRecord,
};
use crate::{Error, Result};
pub use artifacts::directory_tree_sha256;
pub use artifacts::{
    ArtifactListFilter, ArtifactListPage, ArtifactPublication, ArtifactPublicationType,
    BoundedArtifactProjection,
};
pub use control_plane_actions::{
    is_control_plane_lease_conflict_message, ControlPlaneEffectAdmission, ControlPlaneEffectStatus,
    ControlPlaneResourceProjection,
};
pub use control_plane_events::{
    is_log_heartbeat, PreparedControlPlaneEventAppend, CONTROL_PLANE_EVENT_RETENTION_LIMIT,
};
pub use runs::{
    AgentTaskOrchestrationCandidates, AgentTaskRunStateRow, RunMetadataRevision,
    DEFAULT_RUN_PAGE_LIMIT, MAX_EXHAUSTIVE_RUN_ROWS, MAX_RUN_PAGE_LIMIT,
};
pub use work_intents::{WorkIntent, WorkIntentDeferral, WorkIntentRetry};

pub(crate) use helpers::*;
pub(crate) use schema::{
    open_initialized_connection, open_readonly_connection, read_only_busy_evidence,
    sync_every_commit,
};

/// The only schema version this binary creates or opens.
///
/// Older stores are refused rather than migrated (#15742).
pub const CURRENT_SCHEMA_VERSION: i64 = schema::SCHEMA_VERSION;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ObservationDbStatus {
    pub path: String,
    pub exists: bool,
    pub schema_version: i64,
    pub migration_count: i64,
    pub table_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArtifactRecord {
    pub run: RunRecord,
    pub artifact: ArtifactRecord,
}

pub struct ObservationStore {
    connection: Connection,
    path: PathBuf,
    readonly: bool,
    /// Filesystem roots this store was opened against, when it was opened
    /// through a rooted constructor.
    ///
    /// The store spans TWO roots — `data` locates the SQLite database and
    /// `artifacts` locates the bytes the database indexes — so they are held
    /// together rather than as two independently resolvable fields. Resolving
    /// one from injection and the other from ambient process state is the
    /// "split home" defect class this field exists to make impossible (#7505).
    ///
    /// `None` means the store was opened at the ambient boundary; artifact
    /// resolution then falls back to `paths::artifact_root()`.
    roots: Option<PathRoots>,
}
pub use crate::paths::observation_db as database_path;

/// Read local observation-store status without creating the database.
pub use schema::status;

#[cfg(test)]
#[path = "../../../../../tests/core/observation/store_test.rs"]
mod store_test;
