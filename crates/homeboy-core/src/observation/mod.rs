//! Local observation store.
//!
//! Boundary: JSON/files describe desired state (`homeboy.json`, rig specs,
//! stack specs, baselines). SQLite stores observed state from command runs and
//! generated artifacts. This module only provides the storage substrate.

pub mod artifact_preview;
mod budget_findings;
pub mod bundle;
pub mod context;
pub mod disk_budget;
pub mod evidence_report;
mod lifecycle;
pub mod observed_workflow;
mod phase_coverage;
mod phase_spans;
pub use phase_coverage::{PhaseCoverage, PhaseCoverageGap};
pub mod phase_context;
pub mod records;
mod run_failure_causes;
pub mod run_retention_policy;
pub use run_retention_policy::{TerminalRunAgePolicy, TerminalRunCutoffs};

pub mod runs_service;
pub mod store;
mod test_findings;
pub use homeboy_lifecycle_contract::timeline;

pub use lifecycle::{
    finish_run_best_effort, merge_metadata, run_has_active_remote_job, run_owner_pid,
    running_status_note, ActiveObservation, ACTIVE_RUN_ID_ENV, RUN_OWNER_METADATA_KEY,
};

pub use bundle::{
    build_bundle, bundle_artifact_uri, extract_directory_artifact_archive, portable_artifact_label,
    read_bundle_dir, write_bundle_dir, ObservationBundle, ObservationBundleArtifactBytes,
    ObservationBundleManifest, BUNDLE_FORMAT, BUNDLE_VERSION,
};

pub use crate::notification_route::NotificationRoute;
pub use budget_findings::finding_records_from_budget;
pub use context::{
    env_json, resolve_json_value, RunContext, RunProvenance, PROVENANCE_REFERENCE_SCHEMA,
};
pub use homeboy_lifecycle_contract::timeline::{
    ObservationEvent, ObservationPhaseMilestone, ObservationSpanDefinition, ObservationSpanResult,
    ObservationSpanStatus,
};
pub use observed_workflow::{
    finish_adapted_observed_workflow, finish_observed_workflow, ObservationPersistenceWarning,
    ObservedWorkflowRunner, WorkflowObservationAdapter,
};
pub use records::{
    finding_records_from_annotation_file, finding_records_from_annotations_dir,
    finding_records_from_homeboy_findings, finding_records_from_lint,
    ArtifactCleanupCandidateRecord, ArtifactCleanupFilter, ArtifactRecord, ArtifactViewerLink,
    FindingListFilter, FindingRecord, MissionCursor, MissionPage, MissionRecord, NewFindingRecord,
    NewRunRecord, NewRunRecordBuilder, NewTraceRunRecord, NewTraceRunRecordBuilder,
    NewTraceSpanRecord, NewTraceSpanRecordBuilder, RecordedHomeboyFinding, RunCursor,
    RunEvidenceCommands, RunListFilter, RunPage, RunRecord, RunStatus, TraceRunRecord,
    TraceSpanRecord, OWNERLESS_RUNNING_STALE_THRESHOLD_MINUTES, RUNNING_HEARTBEAT_STALE_MINUTES,
};
pub use run_failure_causes::{nested_failure_causes_from_run_detail, RunFailureCause};
pub use store::coordination;
pub use store::{
    directory_tree_sha256, is_control_plane_lease_conflict_message, is_log_heartbeat,
    AgentTaskOrchestrationCandidates, AgentTaskRunStateRow, ArtifactListFilter, ArtifactListPage,
    ArtifactPublication, ArtifactPublicationType, BoundedArtifactProjection,
    ControlPlaneResourceProjection, ObservationDbStatus, ObservationStore,
    PreparedControlPlaneEventAppend, RunMetadataRevision, WorkIntent, WorkIntentDeferral,
    WorkIntentRetry, CURRENT_SCHEMA_VERSION, DEFAULT_RUN_PAGE_LIMIT, LAB_OFFLOAD_METADATA_ENV,
    MAX_EXHAUSTIVE_RUN_ROWS, MAX_RUN_PAGE_LIMIT, PREVIEW_METADATA_ENV, PREVIEW_PUBLIC_URL_ENV,
    SOURCE_SNAPSHOT_METADATA_ENV,
};
pub use test_findings::{
    finding_records_from_failure_clusters, finding_records_from_test_analysis_input,
    homeboy_findings_from_test_analysis_input,
};
