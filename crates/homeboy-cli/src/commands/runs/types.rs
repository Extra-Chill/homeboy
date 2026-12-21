//! Argument, command, and output type definitions for the `runs` command.
//!
//! These are the clap argument/subcommand enums and the serializable output
//! payloads. Behavior lives in [`super::dispatch`] and [`super::handlers`].

use std::path::PathBuf;

use crate::commands::utils::args::{MutationArgs, PresentationArgs};
use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::Value;

use homeboy::core::artifact_links::ArtifactViewerDescriptor;
use homeboy::core::artifacts::{ArtifactPreviewEntrypoint, MatrixArtifactSummary};
use homeboy::core::cleanup::CleanupPolicy;
use homeboy::core::observation::evidence_report::DirectoryArtifactPublicationGuidance;
use homeboy::core::observation::runs_service;
use homeboy::core::observation::ArtifactRecord;
use homeboy::core::resource_lifecycle_index::ResourceLifecycleIndex;
use homeboy::runner::readonly_probe::ReadOnlyProbeDegradation;
use homeboy::runner::runners::RunnerArtifactRef;

use super::bundle::{RunsExportArgs, RunsExportOutput, RunsImportArgs, RunsImportOutput};
use super::common::RunSummary;
use super::compare::{RunsCompareArgs, RunsCompareOutput};
use super::distribution::{RunsDistributionArgs, RunsDistributionOutput};
use super::dossier::RunsDossierOutput;
use super::evidence::RunsEvidenceOutput;
use super::findings;
use super::findings::RunsFindingsOutput;
use super::gh_actions::GhActionsImportOutput;
use super::hotspots::{RunsHotspotsArgs, RunsHotspotsOutput};
use super::latest::{RunsLatestRunArgs, RunsLatestRunOutput};
use super::proof::RunsProofOutput;
use super::reconcile::{RunsReconcileArgs, RunsReconcileOutput};
use super::refs::{RunsRefsArgs, RunsRefsOutput};
use super::report::{ReportArgs, ReportOutput};
use super::resources::{RunsResourcesArgs, RunsResourcesOutput};
use super::watch::{RunsWatchArgs, RunsWatchOutput};
use crate::commands::artifact_postprocess;
use crate::commands::utils::response::{
    CommandActionableMetadata, CommandArtifactRef, CommandNextAction, CommandNextActionKind,
    CommandResultRefs, CommandRunRef,
};

pub(super) const DEFAULT_LIMIT: i64 = 20;

/// Command-layer artifact viewer for hosted blueprint artifacts.
///
/// The viewer is an ecosystem-specific presentation concern, so it lives in the
/// command layer (which composes ecosystem integrations) rather than in core,
/// which stays agnostic and only owns the generic [`ArtifactViewerDescriptor`].
pub const HOSTED_BLUEPRINT_VIEWER: ArtifactViewerDescriptor = ArtifactViewerDescriptor::new(
    "hosted-blueprint",
    "https://example.com/blueprint-viewer/",
    "blueprint-url",
);

#[derive(Args, Clone)]
pub struct RunsArgs {
    #[command(subcommand)]
    pub(super) command: RunsCommand,
}

#[derive(Subcommand, Clone)]
pub(super) enum RunsCommand {
    /// Read the canonical durable event stream for a run.
    Logs(super::RunsLogsArgs),
    /// List persisted runs, including workflow instances with --kind workflow
    List(RunsListArgs),
    /// Aggregate persisted run metadata
    Distribution(RunsDistributionArgs),
    /// Show the latest persisted observation run matching filters
    LatestRun(RunsLatestRunArgs),
    /// Resolve a PR URL, owner/repo#N, PR number, commit SHA prefix, branch or
    /// worktree handle, or id fragment to persisted runs from the run index
    Find(super::find::RunsFindArgs),
    /// Compare selected metrics across persisted run history, or two exact
    /// runs of one kind with `--from-run` / `--to-run`
    Compare(RunsCompareArgs),
    /// Rank where run time goes: `--kind` aggregates durable phase spans by
    /// exclusive self time (with inclusive p50/p95 and version comparison),
    /// `--coverage` reports unattributed gaps; otherwise ranks phase spans
    Hotspots(RunsHotspotsArgs),
    /// Total CPU, instance count and p50/p95 wall time and CPU per step or
    /// phase name, from usage recorded on durable runs
    Profile(super::profile::RunsProfileArgs),
    /// Rank CLI refusals, retries, interventions and stranded green Cooks.
    Friction(super::friction::RunsFrictionArgs),
    /// Reconcile running observation records. `--dry-run` previews the bounded
    /// observation-record scope; without it, only reported orphaned records are
    /// marked stale. Runner sessions and durable agent-task records have
    /// their own reconcilers.
    Reconcile(RunsReconcileArgs),
    /// List durable operator interventions, newest first
    Interventions {
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
    },
    /// Block and stream a run's status until it reaches a terminal state,
    /// exiting with a code that reflects pass/fail. Works for attached and
    /// detached/offloaded runs.
    #[command(visible_aliases = ["follow", "tail"])]
    Watch(RunsWatchArgs),
    /// Cooperatively cancel a persisted foreground run before its next stage.
    Cancel {
        run_id: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Show one persisted run or workflow instance (wf- id)
    Show {
        run_id: String,
        /// Print the full JSON output instead of the compact human summary.
        /// The compact summary surfaces status, key metadata, and artifact
        /// pointers with inspect commands; the full payload is unchanged and
        /// always available with this flag or via `--output <file>`.
        ///
        /// Equivalent to `--format json`, which is the canonical spelling.
        /// Both keep working; neither is required to use the other.
        #[arg(long)]
        json: bool,
        // Canonical presentation vocabulary (#11138). `--format json` means
        // exactly what the `--json` bool above means; `RunsArgs`'s eligibility
        // helpers read the two together via `PresentationArgs::json_or_flag`.
        #[command(flatten)]
        presentation: PresentationArgs,
        /// JSONPath selector(s) projected over the run detail so callers
        /// extract only specific fields instead of the whole structure.
        /// Repeat or comma-separate. Rooted at the run detail, e.g.
        /// `-q '$.status'`, `-q '$.metadata.run_dir'`.
        #[arg(long = "field", short = 'q', value_delimiter = ',')]
        field: Vec<String>,
    },
    /// Show bounded, actionable evidence for one run; use --full for the complete registry report
    Evidence {
        run_id: String,
        /// Show only compact proof signals: verdict, gate failures, and declared signals.
        #[arg(long, conflicts_with_all = ["dossier", "full", "kind", "task", "failure_only"])]
        proof: bool,
        /// Aggregate the actionable read-only dossier for the run.
        #[arg(long, conflicts_with_all = ["proof", "full", "kind", "task", "failure_only"])]
        dossier: bool,
        /// Print the full projection JSON instead of its compact human summary.
        /// Equivalent to `--format json`; plain evidence output is unchanged.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        presentation: PresentationArgs,
        /// Emit the complete lossless evidence report, including every artifact and evidence link.
        #[arg(long)]
        full: bool,
        /// Restrict Cook evidence to this kind.
        #[arg(long)]
        kind: Option<String>,
        /// Restrict Cook evidence to this task.
        #[arg(long)]
        task: Option<String>,
        /// Return only Cook evidence associated with failures.
        #[arg(long)]
        failure_only: bool,
        /// JSONPath selector(s) projected over the evidence result so callers
        /// extract only specific fields instead of the whole structure. Repeat
        /// or comma-separate. Rooted at the evidence payload, e.g.
        /// `-q '$.failure.diagnostic'`, `-q '$.artifact_index.omitted_count'`.
        #[arg(long = "field", short = 'q', value_delimiter = ',')]
        field: Vec<String>,
    },
    /// Explain redacted Lab environment provenance for one run
    Env { run_id: String },
    /// List artifacts recorded for one run
    Artifacts(RunsArtifactsArgs),
    /// Retrieve or sync recorded run artifacts
    Artifact(RunsArtifactArgs),
    /// List findings recorded for one run
    Findings(findings::RunsFindingsArgs),
    /// Export observation records as an inspectable directory bundle
    Export(RunsExportArgs),
    /// Import an observation bundle (default) or ingest GitHub Actions artifacts
    /// (`--from-gh-actions`).
    Import(RunsImportArgs),
    /// Emit stable run/artifact refs for matching runs.
    Refs(RunsRefsArgs),
    /// Inspect resource lifecycle records from resource index files.
    Resources(RunsResourcesArgs),
    /// Render typed projections from Homeboy structured output artifacts.
    Report(ReportArgs),
}

#[derive(Args, Clone, Default)]
pub struct RunsListArgs {
    /// Active Cook triage, including liveness buckets. Requires Cook discovery.
    #[arg(long, conflicts_with_all = ["repo", "task_url", "run_placement", "parent_id", "workspace", "since", "status", "runner", "component_id", "rig", "scenario_id", "running", "until", "id", "command_contains", "correlation", "include_mirrors", "include_active_runner_jobs"])]
    pub active: bool,
    /// Cook discovery: restrict to this repository identity.
    #[arg(long)]
    pub repo: Option<String>,
    /// Cook discovery: restrict to this task URL.
    #[arg(long)]
    pub task_url: Option<String>,
    /// Cook discovery: filter by recorded execution placement, not the global routing policy.
    #[arg(long, value_parser = ["local", "remote", "runner"])]
    pub run_placement: Option<String>,
    /// Cook discovery: restrict to records owned by this parent run or group.
    #[arg(long)]
    pub parent_id: Option<String>,
    /// Cook discovery: restrict to the recorded worktree branch.
    #[arg(long)]
    pub branch: Option<String>,
    /// Cook discovery: opaque continuation from the preceding page. Reuse every filter from the prior page.
    #[arg(long, conflicts_with = "full")]
    pub cursor: Option<String>,
    /// Cook discovery: return every matching record instead of a bounded page.
    #[arg(long, conflicts_with = "limit")]
    pub full: bool,
    /// Query runs from a connected execution runner daemon
    #[arg(long)]
    pub runner: Option<String>,
    /// Run kind: bench, rig, trace, agent-task (alias: cook), etc. Cook discovery flags imply agent-task.
    #[arg(long)]
    pub kind: Option<String>,
    /// Component ID
    #[arg(long = "component")]
    pub component_id: Option<String>,
    /// Rig ID
    #[arg(long)]
    pub rig: Option<String>,
    /// Benchmark scenario ID. Only applies to bench metadata.
    #[arg(long = "scenario")]
    pub scenario_id: Option<String>,
    /// Run status
    #[arg(long)]
    pub status: Option<String>,
    /// Show only in-flight runs. Shorthand for `--status running`; surfaces
    /// runs that could otherwise become ghosts.
    #[arg(long, conflicts_with = "status")]
    pub running: bool,
    /// Only include runs started at or after this RFC-3339 timestamp
    /// (e.g. `2026-07-22T00:00:00Z`) or a relative age (`2d`, `6h`, `30m`).
    #[arg(long)]
    pub since: Option<String>,
    /// Only include runs started at or before this RFC-3339 timestamp or a
    /// relative age (`2d`, `6h`, `30m`).
    #[arg(long)]
    pub until: Option<String>,
    /// Match runs whose persisted id or run-label contains this fragment.
    #[arg(long)]
    pub id: Option<String>,
    /// Match runs whose command string contains this substring.
    #[arg(long = "command-contains")]
    pub command_contains: Option<String>,
    /// Match a persisted working directory or durable agent-task workspace locator.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Resolve controller run, runner job, and mirrored observation records that
    /// share this correlation/lineage fragment (matches persisted id, run-label,
    /// runner id, or job id).
    #[arg(long)]
    pub correlation: Option<String>,
    /// Show every underlying observation row, including runner-execution mirrors
    /// that are collapsed into one canonical row by default.
    #[arg(long)]
    pub include_mirrors: bool,
    /// Maximum runs to return
    #[arg(long, default_value_t = DEFAULT_LIMIT)]
    pub limit: i64,
    /// Include active runner jobs from connected runner daemons
    #[arg(long)]
    pub include_active_runner_jobs: bool,
}

#[derive(Serialize)]
#[serde(tag = "variant", content = "payload", rename_all = "snake_case")]
pub enum RunsOutput {
    List(RunsListOutput),
    Distribution(RunsDistributionOutput),
    LatestRun(RunsLatestRunOutput),
    Find(super::find::RunsFindOutput),
    Compare(RunsCompareOutput),
    Show(RunsShowOutput),
    Proof(RunsProofOutput),
    FieldSelection(RunsFieldSelectionOutput),
    Dossier(RunsDossierOutput),
    Evidence(Box<RunsEvidenceOutput>),
    EvidenceSummary(RunsEvidenceSummaryOutput),
    Env(RunsEnvOutput),
    Artifacts(RunsArtifactsOutput),
    ArtifactList(super::artifact_list::ArtifactListOutput),
    ArtifactAttach(RunsArtifactAttachOutput),
    ArtifactRegister(RunsArtifactRegisterOutput),
    ArtifactGet(RunsArtifactGetOutput),
    ArtifactPreview(RunsArtifactPreviewOutput),
    ArtifactCapture(RunsArtifactCaptureOutput),
    ArtifactCleanupDownloads(RunsArtifactCleanupDownloadsOutput),
    ArtifactCleanupPersisted(RunsArtifactCleanupPersistedOutput),
    ArtifactPostprocess(artifact_postprocess::ArtifactPostprocessCommandOutput),
    Findings(RunsFindingsOutput),
    WorkloadCompare(crate::commands::workload::WorkloadCompareOutput),
    Hotspots(RunsHotspotsOutput),
    Profile(super::profile::RunsProfileOutput),
    Friction(serde_json::Value),
    Reconcile(RunsReconcileOutput),
    Watch(RunsWatchOutput),
    Cancel(RunsCancelOutput),
    Export(RunsExportOutput),
    Import(RunsImportOutput),
    ImportFromGhActions(GhActionsImportOutput),
    Refs(RunsRefsOutput),
    Resources(RunsResourcesOutput),
    ReleaseLock(crate::commands::CommandReport<homeboy::rig::ReleaseLeaseOutcome>),
    Report(ReportOutput),
    /// Domain-owned Cook or workflow payload, preserving the reader schema.
    #[serde(untagged)]
    Cook(Value),
}

#[derive(Serialize)]
pub struct RunsCancelOutput {
    pub command: &'static str,
    pub run_id: String,
    pub status: String,
    pub cancellation: &'static str,
    #[serde(
        rename = "_homeboy_actionable",
        skip_serializing_if = "CommandActionableMetadata::is_empty"
    )]
    pub actionable: CommandActionableMetadata,
}

#[derive(Serialize)]
pub struct RunsListOutput {
    pub command: &'static str,
    pub runs: Vec<RunSummary>,
    /// Number of canonical rows returned in `runs` after filtering and mirror
    /// collapsing.
    pub matched_runs: usize,
    /// Number of runner-execution mirror rows collapsed into canonical rows.
    /// Always 0 when `--include-mirrors` is set. `matched_runs + hidden_mirrors`
    /// equals the post-filter observation row count.
    pub hidden_mirrors: usize,
    /// Read-only remote probes that hit their wall-clock bound while composing
    /// this listing (#10418). A non-empty list means the answer is PARTIAL:
    /// some runner could not be reached in time. An operator can then tell "the
    /// Lab is wedged" from "there is nothing to report".
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub probe_degradations: Vec<ReadOnlyProbeDegradation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_enrichment: Option<RunsRunnerEnrichment>,
    /// Bounded stale-run recovery guidance for the displayed selection. This is
    /// observational only; the action always previews reconciliation first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_runs: Option<RunsStaleRunSummary>,
    /// Provenance filters are evaluated from the controller observation store.
    /// This makes a bounded scan or an unqueried foreign/candidate store visible
    /// instead of conflating it with a confirmed absent record.
    pub search: RunsListSearch,
    #[serde(
        rename = "_homeboy_actionable",
        skip_serializing_if = "CommandActionableMetadata::is_empty"
    )]
    pub actionable: CommandActionableMetadata,
}

#[derive(Serialize)]
pub struct RunsListSearch {
    pub controller_store: &'static str,
    pub scanned_rows: usize,
    pub row_limit: usize,
    pub complete: bool,
    pub foreign_store_status: &'static str,
    pub foreign_store_hint: &'static str,
}

impl RunsListSearch {
    pub fn complete(scanned_rows: usize) -> Self {
        Self {
            controller_store: "queried",
            scanned_rows,
            row_limit: super::handlers::DISCOVERY_SCAN_ROW_LIMIT,
            complete: true,
            foreign_store_status: "not_queried",
            foreign_store_hint: "Candidate binaries and foreign observation stores must mirror records into the controller observation store, or export a bundle and run `homeboy runs import <bundle-dir>`, before runs list can rediscover them.",
        }
    }

    pub fn bounded(scanned_rows: usize) -> Self {
        Self {
            controller_store: "scan_limit_reached",
            scanned_rows,
            row_limit: super::handlers::DISCOVERY_SCAN_ROW_LIMIT,
            complete: false,
            foreign_store_status: "not_queried",
            foreign_store_hint: "Narrow the indexed filters or import/mirror candidate and foreign-store records with `homeboy runs import <bundle-dir>` before treating this result as absent.",
        }
    }
}

#[derive(Clone, Serialize)]
pub struct RunsStaleRunSummary {
    /// Number of displayed rows that are provably stale.
    pub count: usize,
    /// A bounded sample for operators who need to inspect individual rows.
    pub run_ids: Vec<String>,
    /// Number of stale displayed rows omitted from `run_ids`.
    pub omitted_run_count: usize,
    /// The same non-mutating action promoted into the command envelope.
    pub action: CommandNextAction,
}

#[derive(Serialize)]
pub struct RunsRunnerEnrichment {
    pub status: &'static str,
    pub partial: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runner_unavailable: Vec<RunsRunnerUnavailable>,
}

#[derive(Serialize)]
pub struct RunsRunnerUnavailable {
    pub runner_id: String,
    pub code: String,
    pub message: String,
}

#[derive(Serialize)]
pub struct RunsShowOutput {
    pub command: &'static str,
    pub run: RunDetail,
    #[serde(
        rename = "_homeboy_actionable",
        skip_serializing_if = "CommandActionableMetadata::is_empty"
    )]
    pub actionable: CommandActionableMetadata,
}

/// Field-projection result for `runs show -q` / `runs artifact get -q`.
///
/// Carries only the selected fields so callers extract a few values without
/// fetching and grepping the entire run/artifact structure.
#[derive(Serialize)]
pub struct RunsFieldSelectionOutput {
    pub command: &'static str,
    pub run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    pub fields: Vec<RunsSelectedField>,
}

/// Bounded operator projection of a full `runs evidence` report.
///
/// The complete report remains available through `runs evidence --full`; this
/// shape makes the failure and its retrieval path usable for artifact-heavy
/// runs.
#[derive(Serialize)]
pub struct RunsEvidenceSummaryOutput {
    pub schema: &'static str,
    pub byte_limit: usize,
    pub command: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub run: Value,
    pub failure: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic_retrieval_command: Option<String>,
    pub artifact_index: RunsEvidenceArtifactIndexSummary,
    pub evidence_links: RunsEvidenceLinksSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_report_command: Option<String>,
}

#[derive(Serialize)]
pub struct RunsEvidenceArtifactIndexSummary {
    pub count: usize,
    pub file_count: usize,
    pub directory_count: usize,
    pub url_count: usize,
    pub missing_count: usize,
    pub missing_count_known: bool,
    pub total_size_bytes: u64,
    pub artifacts: Vec<Value>,
    pub returned_count: usize,
    pub omitted_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complete_command: Option<String>,
}

#[derive(Serialize)]
pub struct RunsEvidenceLinksSummary {
    pub count: usize,
    pub links: Vec<Value>,
    pub returned_count: usize,
    pub omitted_count: usize,
}

/// One projected `(selector, value)` pair. `value` is the JSON matched at the
/// selector: `null` when nothing matched, the single match, or an array when
/// the selector matched multiple nodes.
#[derive(Serialize)]
pub struct RunsSelectedField {
    pub field: String,
    pub value: Value,
}

#[derive(Serialize)]
pub struct RunsArtifactsOutput {
    pub command: &'static str,
    pub run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
    pub path_guide: RunsArtifactPathGuide,
    pub artifacts: Vec<ArtifactRecord>,
    /// Persisted inventory page details. `--full` omits the limit and returns the
    /// exhaustive listing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<RunsArtifactPage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_lifecycle_index: Option<ResourceLifecycleIndex>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directory_publication: Vec<RunsDirectoryArtifactPublicationGuidance>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preview_entrypoints: Vec<ArtifactPreviewEntrypoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix_summary: Option<MatrixArtifactSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_commands: Vec<RunsArtifactCommandHint>,
    /// Present only when `--pull` was requested. Summarizes the best-effort
    /// retrieval of each artifact's bytes to the operator-local artifact root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull: Option<RunsArtifactPullSummary>,
}

#[derive(Serialize)]
pub struct RunsArtifactPage {
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub next_offset: Option<usize>,
}

#[derive(Serialize)]
pub struct RunsArtifactCommandHint {
    pub artifact_id: String,
    pub kind: String,
    pub token: String,
    pub get_command: String,
}

#[derive(Serialize)]
pub struct RunsDirectoryArtifactPublicationGuidance {
    pub artifact_id: String,
    pub kind: String,
    #[serde(flatten)]
    pub guidance: DirectoryArtifactPublicationGuidance,
}

/// Result of a `runs artifacts <run-id> --pull` retrieval pass.
#[derive(Serialize)]
pub struct RunsArtifactPullSummary {
    /// Operator-local artifact root that retrieved bytes are written under.
    pub pull_root: String,
    /// Artifacts copied from a runner/remote store to the local root this run.
    pub pulled_count: usize,
    /// Artifacts that were already operator-local and self-contained.
    pub already_local_count: usize,
    /// Artifacts that could not be pulled (metadata-only, directories, urls).
    pub skipped_count: usize,
    /// Artifacts whose retrieval was attempted but failed.
    pub failed_count: usize,
    pub entries: Vec<RunsArtifactPullEntry>,
}

/// Per-artifact outcome for a `--pull` retrieval pass.
#[derive(Serialize)]
pub struct RunsArtifactPullEntry {
    pub artifact_id: String,
    /// Storage class observed for the artifact (local_file, remote, metadata_only, other).
    pub storage: &'static str,
    /// Retrieval status: pulled, already_local, skipped, or failed.
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct RunsArtifactPathGuide {
    pub listing_source: String,
    pub operator_local_path_fields: Vec<&'static str>,
    pub runner_path_fields: Vec<&'static str>,
    pub local_path_scope: &'static str,
    pub runner_path_scope: &'static str,
    pub fetch_hint: String,
}

impl RunsArtifactPathGuide {
    pub(crate) fn for_listing(run_id: &str, runner_id: Option<&str>) -> Self {
        let listing_source = runner_id
            .map(|runner_id| format!("connected_runner:{runner_id}"))
            .unwrap_or_else(|| "operator_local_persisted_store".to_string());

        Self {
            listing_source,
            operator_local_path_fields: vec![
                "artifacts[].path when artifacts[].type is file or directory",
                "preview_entrypoints[].public_url when present",
            ],
            runner_path_fields: vec![
                "artifacts[].path when artifacts[].type is remote_file",
                "artifacts[].path values using runner-artifact://",
            ],
            local_path_scope: "Operator-local paths are readable by the Homeboy process that printed this output.",
            runner_path_scope: "Runner paths and runner-artifact:// refs are runner-resident references, not operator-local filesystem paths.",
            fetch_hint: format!(
                "Use `homeboy runs artifact get {run_id} <artifact-id>` to copy an artifact to an operator-local output path. Add `--runner <runner-id>` when fetching directly from a connected runner daemon."
            ),
        }
    }
}

#[derive(Args, Clone)]
pub struct RunsArtifactsArgs {
    /// Display the contents of a Cook artifact by id.
    #[arg(long, conflicts_with = "full")]
    pub show: Option<String>,
    /// Display only the final N lines of the selected Cook artifact.
    #[arg(long, requires = "show")]
    pub tail: Option<usize>,
    /// Observation run id that owns the artifacts
    pub run_id: String,
    /// Query artifacts from a connected execution runner daemon
    #[arg(long)]
    pub runner: Option<String>,
    /// Pull runner/remote artifact bytes to the operator-local artifact root so
    /// the completed run is self-contained. Best-effort and per-artifact: the
    /// listing still prints, and each artifact reports a pull status.
    #[arg(long)]
    pub pull: bool,
    /// Optional directory to write pulled artifact bytes into. Defaults to a
    /// run-scoped path under the operator-local artifact root.
    #[arg(long, requires = "pull")]
    pub pull_dir: Option<PathBuf>,
    /// Exact persisted artifact id token.
    #[arg(long)]
    pub token: Option<String>,
    /// Exact artifact kind.
    #[arg(long)]
    pub kind: Option<String>,
    /// Exact MIME type.
    #[arg(long)]
    pub mime: Option<String>,
    /// Exact original persisted path.
    #[arg(long)]
    pub original_path: Option<String>,
    /// Match a persisted path suffix.
    #[arg(long)]
    pub path_suffix: Option<String>,
    /// Exact `fixture_id` artifact metadata value.
    #[arg(long)]
    pub fixture: Option<String>,
    /// Exact `surface_id` artifact metadata value.
    #[arg(long)]
    pub surface: Option<String>,
    /// Exact `scenario_id` artifact metadata value.
    #[arg(long)]
    pub scenario: Option<String>,
    /// Glob match against the artifact kind/name.
    #[arg(long)]
    pub name_glob: Option<String>,
    /// Maximum records in this page (1-1000).
    #[arg(long, default_value_t = 50)]
    pub limit: i64,
    /// Number of matching records to skip before this page.
    #[arg(long, default_value_t = 0)]
    pub offset: i64,
    /// Return the exhaustive listing and derived summaries.
    #[arg(long)]
    pub full: bool,
}

#[derive(Serialize)]
pub struct RunsEnvOutput {
    pub command: &'static str,
    pub run_id: String,
    pub schema: String,
    pub values_redacted: bool,
    pub summary: RunsEnvSummary,
    pub keys: Vec<RunsEnvKeyOutput>,
}

#[derive(Serialize)]
pub struct RunsEnvSummary {
    pub key_count: usize,
    pub secret_key_count: usize,
    pub public_key_count: usize,
    pub shadowed_key_count: usize,
}

#[derive(Serialize)]
pub struct RunsEnvKeyOutput {
    pub key: String,
    pub classification: String,
    pub value_status: String,
    pub value_preview: String,
    pub winning_source_layer: String,
    pub shadowed_source_layers: Vec<String>,
    pub source_layers: Vec<RunsEnvSourceLayerOutput>,
}

#[derive(Serialize)]
pub struct RunsEnvSourceLayerOutput {
    pub source: String,
    pub status: String,
    pub classification: String,
    pub value_status: String,
}

#[derive(Args, Clone)]
pub struct RunsArtifactArgs {
    #[command(subcommand)]
    pub(super) command: RunsArtifactCommand,
}

#[derive(Subcommand, Clone)]
pub(super) enum RunsArtifactCommand {
    /// List recorded artifacts for a run or all attempts of a Cook.
    List(super::artifact_list::ArtifactListArgs),
    /// Attach an existing runner-side output file to a persisted run
    Attach(RunsArtifactAttachArgs),
    /// Register local command-step evidence with the enclosing rig run.
    Register(RunsArtifactRegisterArgs),
    /// Copy a recorded file artifact to a local path
    Get(RunsArtifactGetArgs),
    /// Print a bounded excerpt of a recorded text artifact without downloading a file
    Show(RunsArtifactShowArgs),
    /// Retrieve one artifact by its `runs evidence` handle or `homeboy://run/.../artifact/...` URI.
    GetHandle(RunsArtifactGetHandleArgs),
    /// Serve a recorded directory artifact with a local static preview URL
    Preview(RunsArtifactPreviewArgs),
    /// Serve a directory artifact using the opaque handle emitted by `runs evidence`.
    PreviewHandle(RunsArtifactPreviewHandleArgs),
    /// Capture generated HTML entrypoint screenshots from a recorded directory artifact
    Capture(RunsArtifactCaptureArgs),
    /// Plan or delete locally cached runner artifact downloads
    CleanupDownloads(RunsArtifactCleanupDownloadsArgs),
    /// Plan or delete persisted local run artifacts and their database records
    CleanupPersisted(RunsArtifactCleanupPersistedArgs),
    /// Run a generic artifact postprocess plan over persisted artifact roots
    Postprocess(artifact_postprocess::ArtifactPostprocessArgs),
}

#[derive(Args, Clone)]
pub struct RunsArtifactRegisterArgs {
    /// Stable artifact kind used by run artifact readers.
    #[arg(long)]
    pub kind: String,
    /// Existing local file or directory to retain.
    #[arg(long)]
    pub path: std::path::PathBuf,
    /// Versioned format identifier for the retained artifact.
    #[arg(long)]
    pub schema: Option<String>,
}

#[derive(Serialize)]
pub struct RunsArtifactRegisterOutput {
    pub command: &'static str,
    #[serde(flatten)]
    pub registration: homeboy::rig::LocalArtifactRegistration,
}

#[derive(Args, Clone)]
pub struct RunsArtifactAttachArgs {
    /// Observation run id that should own the attached artifact
    pub run_id: String,
    /// Runner ID that can read the path
    #[arg(long)]
    pub runner: String,
    /// Absolute runner-side file path under an allowed workspace/output root
    #[arg(long)]
    pub path: String,
    /// Artifact kind/name to record in the observation store
    #[arg(long)]
    pub name: String,
}

#[derive(Serialize)]
pub struct RunsArtifactAttachOutput {
    pub command: &'static str,
    pub run_id: String,
    pub runner_id: String,
    pub source_path: String,
    pub artifact: ArtifactRecord,
}

#[derive(Args, Clone)]
pub struct RunsArtifactGetArgs {
    /// Observation run id that owns the artifact, or one
    /// `homeboy://run/<run-id>/artifact/<artifact-id>` URI naming both
    pub run_id: String,
    /// Artifact id/path token from `homeboy runs artifacts <run-id>`; omit it
    /// when the first argument is an artifact URI
    #[arg(default_value = "", hide_default_value = true)]
    pub artifact_id: String,
    /// Pull the artifact from a connected execution runner daemon
    #[arg(long)]
    pub runner: Option<String>,
    /// Destination file path. Defaults to Homeboy's download cache.
    #[arg(
        long = "to",
        short = 'o',
        id = "artifact_destination",
        value_name = "PATH"
    )]
    pub output: Option<PathBuf>,
    /// JSONPath selector(s) projected over the artifact-get result so callers
    /// extract only specific fields (e.g. `sha256`, `output_path`) instead of
    /// the whole structure. Repeat or comma-separate. Field selection still
    /// writes the artifact bytes when `--to` is set. Example:
    /// `-q '$.sha256'`, `-q '$.output_path'`.
    #[arg(long = "field", short = 'q', value_delimiter = ',')]
    pub field: Vec<String>,
}

#[derive(Args, Clone)]
pub struct RunsArtifactShowArgs {
    pub run_id: String,
    pub artifact_id: String,
    /// Print the last N lines (default 40, maximum 200).
    #[arg(long, conflicts_with = "grep")]
    pub tail: Option<usize>,
    /// Print up to 200 lines containing this literal case-sensitive pattern.
    #[arg(long, value_name = "PATTERN")]
    pub grep: Option<String>,
}

#[derive(Args, Clone)]
pub struct RunsArtifactGetHandleArgs {
    /// Stable bounded opaque artifact handle emitted by `runs evidence`, or the
    /// `homeboy://run/<run-id>/artifact/<artifact-id>` URI failure messages print.
    pub handle: String,
    /// Destination file path. Defaults to Homeboy's download cache.
    #[arg(
        long = "to",
        short = 'o',
        id = "artifact_destination",
        value_name = "PATH"
    )]
    pub output: Option<PathBuf>,
    /// JSONPath selector(s) projected over the retrieval result.
    #[arg(long = "field", short = 'q', value_delimiter = ',')]
    pub field: Vec<String>,
}

#[derive(Serialize)]
pub struct RunsArtifactGetOutput {
    pub command: &'static str,
    pub run_id: String,
    pub artifact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_content_url: Option<String>,
    pub output_path: String,
    pub content_type: Option<String>,
    pub size_bytes: Option<i64>,
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<RunnerArtifactRef>,
}

#[derive(Args, Clone)]
pub struct RunsArtifactPreviewArgs {
    /// Observation run id that owns the artifact
    pub run_id: String,
    /// Directory artifact id/path token from `homeboy runs artifacts <run-id>`
    pub artifact_id: String,
    /// Local loopback port. Defaults to an available ephemeral port.
    #[arg(long)]
    pub port: Option<u16>,
}

#[derive(Args, Clone)]
pub struct RunsArtifactPreviewHandleArgs {
    /// Stable bounded opaque directory-artifact handle emitted by `runs evidence`.
    pub handle: String,
    /// Local loopback port. Defaults to an available ephemeral port.
    #[arg(long)]
    pub port: Option<u16>,
}

#[derive(Serialize)]
pub struct RunsArtifactPreviewOutput {
    pub command: &'static str,
    pub run_id: String,
    pub artifact_id: String,
    pub artifact_path: String,
    pub base_url: String,
    pub process_id: u32,
    pub entrypoints: Vec<ArtifactPreviewEntrypoint>,
    pub stop_hint: String,
}

#[derive(Args, Clone)]
pub struct RunsArtifactCaptureArgs {
    /// Observation run id that owns the artifact
    pub run_id: String,
    /// Directory artifact id/path token from `homeboy runs artifacts <run-id>`
    pub artifact_id: String,
    /// HTML path inside the directory artifact. Repeat for multiple pages.
    #[arg(long = "entrypoint", required = true)]
    pub entrypoints: Vec<String>,
    /// Directory where screenshots and capture-manifest.json should be written
    #[arg(long)]
    pub output_dir: PathBuf,
    /// Local loopback port. Defaults to an available ephemeral port.
    #[arg(long)]
    pub port: Option<u16>,
    /// Browser viewport width in CSS pixels
    #[arg(long, default_value_t = 1280)]
    pub viewport_width: u32,
    /// Browser viewport height in CSS pixels
    #[arg(long, default_value_t = 720)]
    pub viewport_height: u32,
}

/// Output payload types for the `runs artifact capture` subcommand.
///
/// Grouped into a nested module to keep the file's top-level item count under
/// the structural threshold; `pub use capture_types::*` re-exports every type
/// at the original path so external imports and field access are unchanged.
mod capture_types {
    use super::*;

    #[derive(Serialize)]
    pub struct RunsArtifactCaptureOutput {
        pub command: &'static str,
        pub run_id: String,
        pub artifact_id: String,
        pub artifact_path: String,
        pub output_dir: String,
        pub manifest_path: String,
        pub base_url: String,
        pub viewport: RunsArtifactCaptureViewport,
        pub browser: RunsArtifactCaptureBrowser,
        pub pages: Vec<RunsArtifactCapturePage>,
    }

    #[derive(Serialize, Clone)]
    pub struct RunsArtifactCaptureViewport {
        pub width: u32,
        pub height: u32,
    }

    #[derive(Serialize)]
    pub struct RunsArtifactCaptureBrowser {
        pub command: String,
        pub available: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }

    #[derive(Serialize)]
    pub struct RunsArtifactCapturePage {
        pub entrypoint: String,
        pub page_url: String,
        pub screenshot_path: String,
        pub viewport: RunsArtifactCaptureViewport,
        pub status: String,
        pub timing_ms: u128,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }
}
pub use capture_types::*;

#[derive(Args, Clone, Default)]
pub struct RunsArtifactCleanupDownloadsArgs {
    // Delete the planned cached downloads. Without this flag, only reports
    // the plan. Shared plan-default mutation group (#11139).
    #[command(flatten)]
    pub mutation: MutationArgs,
    /// Limit cleanup to one runner id under the local runner artifact cache.
    #[arg(long)]
    pub runner: Option<String>,
    /// Limit cleanup to one run id. Requires --runner.
    #[arg(long)]
    pub run_id: Option<String>,
}

#[derive(Serialize)]
pub struct RunsArtifactCleanupDownloadsOutput {
    pub command: &'static str,
    pub cleanup_category: &'static str,
    pub canonical_cleanup_command: String,
    pub specialist_cleanup_command: &'static str,
    pub dry_run: bool,
    /// The resolved policy this invocation applied.
    pub retention: CleanupPolicy,
    /// The cache scope inspected, narrowed by `--runner` / `--run-id`.
    pub root: String,
    /// Fixed age floor. Not overridable: see
    /// `runs_service::RUNNER_DOWNLOAD_MIN_AGE`.
    pub min_age_seconds: u64,
    /// Whether the non-terminal-run veto could be evaluated. `unavailable`
    /// means every candidate was retained.
    pub liveness: runs_service::RunnerDownloadLiveness,
    pub inspected_count: usize,
    pub planned_count: usize,
    pub removed_count: usize,
    pub skipped_count: usize,
    pub file_count: usize,
    pub directory_count: usize,
    pub planned_size_bytes: u64,
    pub removed_size_bytes: u64,
    pub truncated: bool,
    pub rows: Vec<runs_service::RunnerDownloadCleanupRow>,
}

#[derive(Args, Clone)]
pub struct RunsArtifactCleanupPersistedArgs {
    // Delete planned artifact files/directories and their DB rows. Without
    // this flag, only reports the plan. Shared plan-default mutation group
    // (#11139).
    #[command(flatten)]
    pub mutation: MutationArgs,
    /// Override the owning run's retention window, measured from when it finished.
    /// If omitted, use `retention.terminal_run_days` and the run age floors.
    #[arg(long)]
    pub older_than_days: Option<i64>,
    /// Limit cleanup to one run id.
    #[arg(long)]
    pub run_id: Option<String>,
    /// Limit cleanup to one artifact kind.
    #[arg(long)]
    pub kind: Option<String>,
    /// Limit cleanup to one artifact type (`file` or `directory`).
    #[arg(long = "type")]
    pub artifact_type: Option<String>,
    /// Limit cleanup to one run kind (`bench`, `trace`, etc.).
    #[arg(long)]
    pub run_kind: Option<String>,
    /// Limit cleanup to one component id.
    #[arg(long = "component")]
    pub component_id: Option<String>,
    /// Maximum artifact rows to inspect in one invocation.
    /// Defaults to the configured `retention.limit`.
    #[arg(long)]
    pub limit: Option<i64>,
}

#[derive(Serialize)]
pub struct RunsArtifactCleanupPersistedOutput {
    pub command: &'static str,
    pub dry_run: bool,
    /// The resolved policy this invocation applied.
    pub retention: CleanupPolicy,
    pub artifact_root: String,
    pub older_than_days: i64,
    pub inspected_count: usize,
    pub planned_record_count: usize,
    pub planned_file_count: usize,
    pub planned_directory_count: usize,
    pub planned_size_bytes: u64,
    pub removed_record_count: usize,
    pub removed_file_count: usize,
    pub removed_directory_count: usize,
    pub removed_size_bytes: u64,
    pub skipped_count: usize,
    pub rows: Vec<RunsArtifactCleanupPersistedRow>,
}

pub type RunsArtifactCleanupPersistedRow = runs_service::PersistedArtifactCleanupRow;

#[derive(Serialize)]
pub struct RunDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<String>,
    #[serde(flatten)]
    pub summary: RunSummary,
    /// The observation row's own status when the run is a durable agent-task
    /// run and `status` carries the canonical Cook state instead (#15885).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation_status: Option<String>,
    /// The canonical Cook verdict for an agent-task run: the same state,
    /// gate result and next action `agent-task status` reports (#15885).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cook: Option<crate::commands::cook_verdict::CookVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<homeboy::core::control_plane_contract::ControlPlaneRunPlacement>,
    pub homeboy_version: Option<String>,
    /// CPU, wall time and peak memory per step or phase, sorted by CPU.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<homeboy::core::performance_hotspots::RunResources>,
    pub metadata: Value,
    pub artifacts: Vec<ArtifactRecord>,
}

pub(super) fn actionable_for_run_summary(run: &RunSummary) -> CommandActionableMetadata {
    CommandActionableMetadata::for_run(run_ref_from_summary(run))
        .with_next_action(
            CommandNextAction::new("show run", format!("homeboy runs show {}", run.id))
                .with_kind(CommandNextActionKind::Show),
        )
        .with_next_action(
            CommandNextAction::new("watch run", format!("homeboy runs watch {}", run.id))
                .with_kind(CommandNextActionKind::Watch),
        )
        .with_next_action(
            CommandNextAction::new(
                "list artifacts",
                format!("homeboy runs artifacts {}", run.id),
            )
            .with_kind(CommandNextActionKind::Artifacts),
        )
}

pub(super) fn actionable_for_run_list(
    runs: &[RunSummary],
    stale_runs: Option<&RunsStaleRunSummary>,
) -> CommandActionableMetadata {
    let run_refs = runs.iter().map(run_ref_from_summary).collect::<Vec<_>>();
    let next_actions = stale_runs
        .map(|stale_runs| vec![stale_runs.action.clone()])
        .unwrap_or_default();

    CommandActionableMetadata {
        run: run_refs.first().cloned(),
        refs: CommandResultRefs {
            runs: run_refs,
            ..Default::default()
        },
        next_actions,
        ..Default::default()
    }
}

pub(super) fn stale_runs_reconcile_action() -> CommandNextAction {
    CommandNextAction::new(
        "preview stale-run reconciliation (non-mutating)",
        "homeboy runs reconcile --dry-run",
    )
    .with_kind(CommandNextActionKind::Repair)
}

pub(super) fn actionable_for_run_detail(run: &RunDetail) -> CommandActionableMetadata {
    let mut metadata = actionable_for_run_summary(&run.summary);
    metadata.artifacts = run
        .artifacts
        .iter()
        .map(|artifact| CommandArtifactRef {
            id: artifact.id.clone(),
            kind: artifact.kind.clone(),
            uri: artifact
                .public_url
                .clone()
                .or_else(|| artifact.viewer_url.clone())
                .or_else(|| artifact.url.clone())
                .unwrap_or_else(|| artifact.path.clone()),
            semantic_key: Some(artifact.artifact_type.clone()),
        })
        .collect();
    metadata.next_actions.extend(
        run.artifacts
            .iter()
            .filter(|artifact| artifact.artifact_type == "file")
            .map(|artifact| {
                CommandNextAction::new(
                    format!("get artifact {}", artifact.id),
                    format!(
                        "homeboy runs artifact get {} {} -o <path>",
                        run.summary.id, artifact.id
                    ),
                )
                .with_kind(CommandNextActionKind::Artifacts)
            }),
    );
    metadata
}

fn run_ref_from_summary(run: &RunSummary) -> CommandRunRef {
    CommandRunRef {
        id: run.id.clone(),
        kind: run.kind.clone(),
        source: "homeboy-observation-store".to_string(),
        location: run.cwd.clone(),
        started_at: Some(run.started_at.clone()),
        updated_at: None,
        finished_at: run.finished_at.clone(),
        status_command: format!("homeboy runs show {}", run.id),
        watch_command: format!("homeboy runs watch {}", run.id),
    }
}
