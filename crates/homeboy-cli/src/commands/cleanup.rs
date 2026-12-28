use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use homeboy::core::cleanup::{
    self, ArtifactCleanupOptions, ArtifactCleanupScope, ArtifactCleanupSort, CleanupPolicy,
    CleanupPolicyOverrides,
};
use homeboy::core::daemon::controller_job_driver::{
    self, ControllerJobDriver, ControllerJobHandle, ControllerJobPublicError,
};
use homeboy::core::daemon::{ControllerJobSubmission, LocalControllerJobClient};
use homeboy::core::defaults;
use homeboy::core::engine;
use homeboy::core::error::posix_quote_arg;
use homeboy::core::observation::runs_service::{
    self, OrphanedArtifactBytesCleanupOptions, PersistedArtifactCleanupOptions,
    RunnerDownloadCleanupOptions,
};
use homeboy::core::observation::TerminalRunAgePolicy;
use homeboy::core::output::OutputBudget;
use homeboy::core::worktree::{self, WorktreeCleanupOptions, WorktreeCleanupOutput};
use homeboy::runner::runners::{
    self as runner, RunnerBinaryCachePruneOptions, RunnerBinaryCachePruneOutput,
    RunnerWorkspacePruneOptions, RunnerWorkspacePruneOutput,
};
pub use homeboy_command_contract::cleanup::{
    runtime_tmp_commands, CleanupArgs, CleanupArtifactsArgs, CleanupArtifactsSortArg,
    CleanupCategoryArg, CleanupCommand, CleanupInventoryCategoryMetadata,
    CleanupRetainedStorageArgs, LEAKED_TEST_HOMES_METADATA, RELEASE_ARTIFACTS_METADATA,
    RUNNER_DOWNLOADS_METADATA,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::runs::cleanup_executor_evidence;
use super::utils::response::{CommandActionableMetadata, CommandNextAction, CommandNextActionKind};
use super::CmdResult;

mod cook_baselines;
#[cfg(test)]
mod disk_reclaim_tests;
mod gate_inputs;
mod retention_output;
mod storage_maintenance;

use gate_inputs::gate_inputs_category;
pub(crate) use storage_maintenance::register_storage_maintenance;

const CLEANUP_CATEGORY_CHILD_ENV: &str = "HOMEBOY_INTERNAL_CLEANUP_CATEGORY_CHILD";
const CLEANUP_CATEGORY_CHILD_TIMEOUT_ENV: &str = "HOMEBOY_INTERNAL_CLEANUP_CATEGORY_TIMEOUT_MS";
const CLEANUP_CHILD_TERMINATION_ALLOWANCE: Duration = Duration::from_secs(5);
const CLEANUP_CATEGORY_HEARTBEAT: Duration = Duration::from_secs(5);
/// Time reserved for the repo-artifact category to report after its last root.
const REPO_ARTIFACT_REPORTING_HEADROOM: Duration = Duration::from_secs(2);
/// Time reserved for the runtime-temp category to release its cleanup lock and
/// serialize its report after the sweep stops.
const RUNTIME_TMP_REPORTING_HEADROOM: Duration = Duration::from_secs(2);
const CLEANUP_CATEGORY_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
#[cfg(any(test, feature = "test-support"))]
const CLEANUP_CATEGORY_FIXTURE_ENV: &str = "HOMEBOY_TEST_CLEANUP_CATEGORY_FIXTURE";
#[cfg(any(test, feature = "test-support"))]
const CLEANUP_CATEGORY_TIMEOUT_ENV: &str = "HOMEBOY_TEST_CLEANUP_CATEGORY_TIMEOUT_MS";

struct CleanupProgressContext {
    run_ref: String,
    report: Box<dyn FnMut(Value) -> homeboy::core::Result<()>>,
}

thread_local! {
    static CLEANUP_PROGRESS_CONTEXT: RefCell<Option<CleanupProgressContext>> = const { RefCell::new(None) };
}

fn with_cleanup_progress_context<T>(context: CleanupProgressContext, run: impl FnOnce() -> T) -> T {
    CLEANUP_PROGRESS_CONTEXT.with(|active| {
        let previous = active.replace(Some(context));
        let result = run();
        active.replace(previous);
        result
    })
}

fn report_cleanup_progress(progress: Value) {
    CLEANUP_PROGRESS_CONTEXT.with(|active| {
        if let Some(context) = active.borrow_mut().as_mut() {
            let _ = (context.report)(progress);
        }
    });
}

fn active_cleanup_run_ref() -> Option<String> {
    CLEANUP_PROGRESS_CONTEXT.with(|active| {
        active
            .borrow()
            .as_ref()
            .map(|context| context.run_ref.clone())
    })
}

#[derive(Serialize)]
struct AutomaticRetentionControllerOutput {
    command: &'static str,
    status: &'static str,
    /// Coordination record holding the controller pass state.
    state_key: String,
    resume_command: &'static str,
    reconciliation: homeboy::agents::agent_task_service::AgentTaskReconcileReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Value>,
    /// Which phases this pass ran and deferred; the controller record's
    /// cursor is `rotation.next_phase`.
    rotation: AutomaticRetentionRotation,
    repo_artifacts: Value,
    cleanup: Value,
}

/// Categories the unattended retention pass sweeps.
///
/// Five categories are deliberately outside unattended scope and each records
/// why in [`AUTOMATIC_RETENTION_OUT_OF_SCOPE`]. Two more were outside it by
/// omission rather than by decision: `remote-lab-workspaces` and
/// `runner-binary-caches` accumulate on remote hosts an operator rarely
/// inspects, which is precisely where nothing reclaims them by hand (#11131).
/// Both are cursor-paginated and bounded -- workspace pruning by
/// `RUNNER_WORKSPACE_APPLY_PASSES` and a page limit, cache pruning by a single
/// age-floored pass -- so they fit the pass's wall-clock budget, and every
/// category runs through `isolate_cleanup_category`, so a disconnected or
/// failing runner degrades that one category instead of the sweep.
///
/// `leaked-test-homes` is unattended for the reason it exists: the process that
/// would have cleaned up after itself was killed, so *nothing* reclaims these
/// bytes by hand, and they arrive at hundreds of megabytes each (#11073). It is
/// bounded by an age floor, a byte ceiling, and the scan limit, and it can only
/// ever reach a directory whose owning process is gone.
///
/// `release-artifacts` is unattended for the same reason: nothing reclaimed the
/// durable release store by hand either, and it reached 6.1 GB with 6.0 GB of
/// that a single repository's fourteen ~435 MB builds (#14223). It is bounded
/// by a per-repository count, a per-repository byte ceiling, an age floor, and
/// the scan limit; the newest release of every repository is structurally
/// unreachable; and everything it can remove is a local copy of bytes already
/// published to an immutable GitHub Release tag.
const AUTOMATIC_RETENTION_CATEGORIES: [CleanupCategoryArg; 11] = [
    CleanupCategoryArg::CookBaselines,
    CleanupCategoryArg::TerminalRuns,
    CleanupCategoryArg::PersistedRunArtifacts,
    CleanupCategoryArg::OrphanedArtifactBytes,
    CleanupCategoryArg::RuntimeTmp,
    CleanupCategoryArg::LeakedTestHomes,
    CleanupCategoryArg::ReleaseArtifacts,
    CleanupCategoryArg::ControllerScratch,
    CleanupCategoryArg::RemoteLabWorkspaces,
    CleanupCategoryArg::RunnerBinaryCaches,
    CleanupCategoryArg::ExternalStorage,
];

/// Categories held out of the unattended pass on purpose, with the reason.
///
/// Written down so the difference between "decided against" and "forgotten" is
/// visible. `runner-downloads` and `task-worktrees` can hold live inputs a
/// running job still needs; `shared-cargo-targets` is reclaimed by its own
/// cursor-resumed owner (`run_automatic_cargo_retention`) and must not enter
/// the aggregate sweep. `repo-artifacts` is likewise reclaimed by its own
/// owner, `try_run_automatic_artifact_retention_in_root`, over registered
/// workspace roots. Both owners are still phases of the one unattended
/// rotation (`automatic_retention_phases`) and draw on its one budget.
/// Read only by
/// `every_cleanup_category_is_either_swept_unattended_or_held_out_with_a_reason`,
/// which partitions `CleanupCategoryArg` across this table and
/// `AUTOMATIC_RETENTION_CATEGORIES`. It is a specification the test enforces
/// against a live enum, not unreached code: deleting it would let a fourteenth
/// category ship with no unattended-retention decision recorded (#11131).
#[allow(
    dead_code,
    reason = "Partition table asserted by every_cleanup_category_is_either_swept_unattended_or_held_out_with_a_reason."
)]
const AUTOMATIC_RETENTION_OUT_OF_SCOPE: [(CleanupCategoryArg, &str); 6] = [
    (
        CleanupCategoryArg::GateInputs,
        "reclaimed by the daemon's bounded storage maintenance pass",
    ),
    (
        CleanupCategoryArg::RunnerDownloads,
        "may hold inputs a running job still needs",
    ),
    (
        CleanupCategoryArg::TaskWorktrees,
        "may hold uncommitted operator work",
    ),
    (
        CleanupCategoryArg::SharedCargoTargets,
        "reclaimed by its own budgeted cargo retention pass",
    ),
    (
        CleanupCategoryArg::RepoArtifacts,
        "reclaimed by automatic artifact retention over registered roots",
    ),
    (
        CleanupCategoryArg::CallerCargoTargets,
        "deletes directories Homeboy did not create; an operator sweep decides",
    ),
];

pub fn run(args: CleanupArgs, placement: homeboy::cli_surface::Placement) -> CmdResult<Value> {
    match args.command {
        Some(CleanupCommand::Artifacts(args)) => {
            let options = ArtifactCleanupOptions {
                path: args.path,
                scope: args
                    .all_worktrees
                    .then_some(ArtifactCleanupScope::RepositoryWorktrees)
                    .unwrap_or_default(),
                apply: args.apply,
                self_artifacts: args.self_artifacts,
                temp_roots: args.temp_root,
                sort: match args.sort {
                    CleanupArtifactsSortArg::Discovery => ArtifactCleanupSort::Discovery,
                    CleanupArtifactsSortArg::Size => ArtifactCleanupSort::Size,
                },
                limit: args.limit,
                cursor: args
                    .cursor
                    .as_deref()
                    .map(cleanup::parse_artifact_cleanup_cursor)
                    .transpose()?,
                merged_only: args.merged_only,
                min_age_days: args.min_age_days,
                include_active_worktrees: args.include_active_worktrees,
                max_scan_duration: None,
            };
            let output = cleanup::cleanup_artifacts(options.clone())?;
            let mut result = serde_json::to_value(&output).map_err(|err| {
                homeboy::core::Error::internal_json(
                    err.to_string(),
                    Some("serialize cleanup artifacts output".to_string()),
                )
            })?;
            if !args.verbose {
                let replay =
                    cleanup::artifact_cleanup_apply_command(&options, options.cursor.as_ref());
                let export = format!("{replay} --verbose");
                let mut budget = OutputBudget::COLLECTION;
                if let Some(limit) = args.limit {
                    budget.max_items = budget.max_items.min(limit);
                }
                // Compute reason counts before projecting the skipped sample.
                result["skipped_counts_by_reason"] =
                    serde_json::json!(skipped_counts_by_reason(&result));
                bound_category_evidence(
                    &mut result,
                    budget,
                    output.next_command.as_deref().unwrap_or(&replay),
                    &export,
                );
            }
            Ok((result, 0))
        }
        Some(CleanupCommand::RetainedStorage(args)) => bounded_retained_storage_report(args),
        Some(CleanupCommand::AutomaticRetention) => automatic_retention(),
        Some(CleanupCommand::CompactStore) => {
            let store =
                homeboy::core::observation::ObservationStore::open_initialized_for_lifecycle()?;
            let converted = store.compact_store()?;
            Ok((
                serde_json::json!({"auto_vacuum": "incremental", "converted": converted}),
                0,
            ))
        }
        Some(CleanupCommand::Status(args)) => {
            cleanup_job_status(&args.job_id, args.full).map(|output| (output, 0))
        }
        Some(CleanupCommand::Resume(args)) => {
            cleanup_job_resume(&args.job_id).map(|output| (output, 0))
        }
        None if args.apply => apply_cleanup(args, placement),
        None => cleanup_inventory(args).map(|result| (result.output, result.exit_code)),
    }
}

const CLEANUP_JOB_TYPE: &str = "cleanup.inventory";
const CLEANUP_JOB_VERSION: u32 = 1;

/// Registers cleanup with the daemon's generic durable-job infrastructure. The
/// command owns cleanup semantics; the daemon only owns process-independent
/// admission, recovery, and durable progress.
pub(crate) fn register_cleanup_job_driver() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        controller_job_driver::register_controller_job_driver(Arc::new(CleanupJobDriver))
            .expect("register cleanup controller job driver");
    });
}

struct CleanupJobDriver;

impl ControllerJobDriver for CleanupJobDriver {
    fn job_type(&self) -> &'static str {
        CLEANUP_JOB_TYPE
    }
    fn version(&self) -> u32 {
        CLEANUP_JOB_VERSION
    }

    fn public_request(&self, request: &Value) -> homeboy::core::Result<Value> {
        let args: CleanupArgs =
            serde_json::from_value(request.clone()).map_err(cleanup_job_parse_error)?;
        Ok(serde_json::json!({
            "mode": "apply",
            "include_count": args.include.len(),
            "exclude_count": args.exclude.len(),
            // Reported by name, not folded into a count: this one widens a
            // delete predicate, so a durable job record must show it (#11128).
            "include_untagged": args.include_untagged,
            "full_evidence": args.full,
        }))
    }

    fn public_progress(&self, progress: &Value) -> homeboy::core::Result<Value> {
        Ok(progress.clone())
    }

    fn public_result(&self, result: &Value) -> homeboy::core::Result<Value> {
        // `cleanup status --full` retrieves the durable terminal record. The
        // command's normal receipt/status projections remain compact below.
        Ok(result.clone())
    }

    fn public_error(&self, error: &homeboy::core::Error) -> ControllerJobPublicError {
        ControllerJobPublicError {
            message: "durable cleanup failed; inspect cleanup status for retained evidence"
                .to_string(),
            data: serde_json::json!({
                "code": error.code.as_str(),
                "kind": error.details.get("kind").cloned().unwrap_or(Value::Null),
                "failed_category_count": error.details.get("failed_category_count").cloned().unwrap_or(Value::Null),
            }),
        }
    }

    fn validate_secret_references(&self, request: &Value) -> homeboy::core::Result<()> {
        let args: CleanupArgs =
            serde_json::from_value(request.clone()).map_err(cleanup_job_parse_error)?;
        if !args.apply || args.command.is_some() {
            return Err(homeboy::core::Error::validation_invalid_argument(
                "cleanup_job",
                "durable cleanup jobs must contain an aggregate apply request",
                None,
                None,
            ));
        }
        Ok(())
    }

    fn execute(
        &self,
        prepared: Value,
        handle: ControllerJobHandle,
    ) -> homeboy::core::Result<Value> {
        self.run(prepared, handle)
    }

    fn resume(
        &self,
        checkpoint: Value,
        handle: ControllerJobHandle,
    ) -> homeboy::core::Result<Value> {
        if let Some(result) = checkpoint.get("completed") {
            return completed_cleanup_job_result(result.clone());
        }
        self.run(
            checkpoint.get("request").cloned().unwrap_or(checkpoint),
            handle,
        )
    }

    fn cancel(&self, _prepared: &Value) -> homeboy::core::Result<()> {
        Ok(())
    }
}

impl CleanupJobDriver {
    fn run(&self, request: Value, handle: ControllerJobHandle) -> homeboy::core::Result<Value> {
        let args: CleanupArgs = serde_json::from_value(request).map_err(cleanup_job_parse_error)?;
        if handle.is_cancelled() {
            return Ok(serde_json::json!({ "phase": "cancelled" }));
        }
        handle.checkpoint(serde_json::to_value(&args).map_err(|error| {
            homeboy::core::Error::internal_json(
                error.to_string(),
                Some("serialize cleanup checkpoint".to_string()),
            )
        })?)?;
        handle.progress(serde_json::json!({ "phase": "running" }))?;
        let checkpoint_request = serde_json::to_value(&args).map_err(|error| {
            homeboy::core::Error::internal_json(
                error.to_string(),
                Some("serialize cleanup recovery request".to_string()),
            )
        })?;
        let progress_handle = handle.clone();
        let job_id = handle.job_id();
        let result = with_cleanup_progress_context(
            CleanupProgressContext {
                run_ref: format!("homeboy://job/{job_id}"),
                report: Box::new(move |progress| progress_handle.progress(progress)),
            },
            || {
                // A durable job retains partial, resumable evidence as a
                // successful pass. Only an interactive cleanup must turn that
                // state into a failing command envelope.
                cleanup_inventory_with_deadline(args, cleanup_inventory_deadline())
            },
        )?;
        let output = serde_json::json!({
            "phase": if result.exit_code == 0 { "completed" } else { "partial_failure" },
            "exit_code": result.exit_code,
            "evidence": result.output,
        });
        // Keep both the original request and completed result. Recovery after a
        // terminal-write interruption must not deserialize terminal evidence as
        // a request or repeat an already completed cleanup.
        handle.checkpoint(
            serde_json::json!({ "request": checkpoint_request, "completed": output }),
        )?;
        handle.progress(serde_json::json!({
            "phase": output["phase"],
            "failed_category_count": output.pointer("/evidence/failed_category_count").cloned().unwrap_or(Value::Null),
            "evidence_command": format!("homeboy cleanup status {job_id} --full"),
        }))?;
        completed_cleanup_job_result(output)
    }
}

fn completed_cleanup_job_result(output: Value) -> homeboy::core::Result<Value> {
    if output.get("exit_code").and_then(Value::as_i64).unwrap_or(0) == 0 {
        return Ok(output);
    }
    let failed_category_count = output
        .pointer("/evidence/failed_category_count")
        .cloned()
        .unwrap_or(Value::Null);
    let mut error = homeboy::core::Error::internal_unexpected(
        "cleanup completed with one or more failed categories",
    );
    error.details = serde_json::json!({
        "kind": "cleanup_partial_failure",
        "failed_category_count": failed_category_count,
        "completed": output,
    });
    error.retryable = Some(true);
    Err(error)
}

fn cleanup_job_parse_error(error: serde_json::Error) -> homeboy::core::Error {
    homeboy::core::Error::validation_invalid_argument(
        "cleanup_job",
        format!("invalid durable cleanup request: {error}"),
        None,
        None,
    )
}

/// Apply cleanup, falling back to a store-free sweep when the durable path
/// cannot start.
///
/// `--apply` normally runs through the daemon so the sweep is durable and
/// recoverable. Reaching the daemon needs the controller's own persistent
/// state, which needs the filesystem — so at zero free inodes the submission
/// fails and the operator is left with no way to reclaim anything. That is the
/// #10603 deadlock in its purest form: *the only tool that can free space
/// cannot start.*
///
/// The fallback is deliberately narrow. It triggers only when the failure is
/// positively identified as exhausted storage, either by the submission error
/// itself or by an observation-store probe. While the store still opens, every
/// requested category runs here with its usual guards; only a store that cannot
/// open limits the sweep to the store-free categories. A daemon that is merely down, or a
/// database that is merely corrupt, still surfaces its own error — silently
/// downgrading a durable `--apply` into a partial in-process sweep for an
/// unrelated fault would be worse than failing.
fn apply_cleanup(
    args: CleanupArgs,
    placement: homeboy::cli_surface::Placement,
) -> CmdResult<Value> {
    if placement.is_explicit_local_override() {
        return synchronous_cleanup(args, "explicit operator --placement local".to_string());
    }

    match submit_cleanup(&args) {
        Ok(output) => Ok((output, 0)),
        Err(error) => {
            cleanup_without_submission(args, error, cleanup::observation_store_availability)
        }
    }
}

fn cleanup_without_submission(
    args: CleanupArgs,
    error: homeboy::core::Error,
    probe_store: impl FnOnce() -> cleanup::StoreAvailability,
) -> CmdResult<Value> {
    // The degraded sweep only needs the overrides for store-free cleanup.
    let overrides = CleanupPolicyOverrides {
        runtime_tmp_managed_days: args.runtime_tmp_managed_older_than_days,
        limit: args.limit,
        ..CleanupPolicyOverrides::default()
    };
    let store = probe_store();
    if !error.is_storage_exhausted() && !store.is_storage_exhausted() {
        return Err(error);
    }
    let reason = format!(
        "durable cleanup could not be submitted because storage is exhausted: {}",
        error.message
    );
    if store.is_available() {
        return synchronous_cleanup(args, reason);
    }

    let policy =
        cleanup::cleanup_policy_from_retention(&defaults::load_config().retention, overrides)?;
    let outcome = cleanup::degraded_cleanup(
        cleanup::DegradedCleanupOptions::from_policy(&policy, true),
        store,
        reason,
    );
    serde_json::to_value(&outcome)
        .map(|mut output| {
            if !args.full {
                let budget = cleanup_detail_budget(args.limit);
                let export = cleanup_replay_command(&args, true, true);
                if let Some(categories) = output["categories"].as_array_mut() {
                    for category in categories {
                        bound_category_evidence(category, budget, outcome.next_command, &export);
                    }
                }
            }
            (output, 0)
        })
        .map_err(|error| {
            homeboy::core::Error::internal_json(
                error.to_string(),
                Some("serialize degraded cleanup output".to_string()),
            )
        })
}

fn synchronous_cleanup(args: CleanupArgs, reason: String) -> CmdResult<Value> {
    let mut result = cleanup_inventory(args)?;
    result.output["execution"] = serde_json::json!({
        "placement": "local",
        "mode": "synchronous",
        "durable": false,
        "reason": reason,
    });
    Ok((result.output, result.exit_code))
}

fn submit_cleanup(args: &CleanupArgs) -> homeboy::core::Result<Value> {
    let request = serde_json::to_value(args).map_err(|error| {
        homeboy::core::Error::internal_json(
            error.to_string(),
            Some("serialize cleanup job request".to_string()),
        )
    })?;
    // A completed cleanup describes the inventory that existed when it ran, not
    // a standing claim over future inventory with the same command arguments.
    let invocation_id = uuid::Uuid::new_v4();
    let active_request_id =
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, request.to_string().as_bytes());
    let submission = LocalControllerJobClient::connect_current_build()?.submit_with_disposition(
        serde_json::json!({
            "type": CLEANUP_JOB_TYPE,
            "version": CLEANUP_JOB_VERSION,
            "idempotency_key": format!("cleanup-inventory-{invocation_id}"),
            "active_idempotency_key": format!("cleanup-inventory-active-{active_request_id}"),
            "request": request,
        }),
    )?;
    Ok(compact_cleanup_submission(&submission))
}

fn cleanup_job_status(job_id: &str, full: bool) -> homeboy::core::Result<Value> {
    let job = LocalControllerJobClient::connect_existing_job(job_id)?.status(job_id)?;
    if full {
        return serde_json::to_value(job).map_err(|error| {
            homeboy::core::Error::internal_json(
                error.to_string(),
                Some("serialize cleanup job evidence".to_string()),
            )
        });
    }
    Ok(compact_cleanup_job(&job, "status"))
}

fn cleanup_job_resume(job_id: &str) -> homeboy::core::Result<Value> {
    // Starting is idempotent: a running or terminal job returns its durable state.
    Ok(compact_cleanup_job(
        &LocalControllerJobClient::connect_existing_job(job_id)?.start(job_id)?,
        "resume",
    ))
}

fn compact_cleanup_job(job: &homeboy::core::api_jobs::Job, command: &'static str) -> Value {
    let job = serde_json::to_value(job).unwrap_or(Value::Null);
    serde_json::json!({
        "command": format!("cleanup.{command}"),
        "job_id": job.get("id").cloned().unwrap_or(Value::Null),
        "status": job.get("status").cloned().unwrap_or(Value::Null),
        "progress": job.pointer("/metadata/progress").cloned().unwrap_or(Value::Null),
        "status_command": format!("homeboy cleanup status {}", job.get("id").and_then(Value::as_str).unwrap_or("<job-id>")),
        "evidence_command": format!("homeboy cleanup status {} --full", job.get("id").and_then(Value::as_str).unwrap_or("<job-id>")),
    })
}

fn compact_cleanup_submission(submission: &ControllerJobSubmission) -> Value {
    let mut output = compact_cleanup_job(&submission.job, "submitted");
    output["submission"] = serde_json::json!({
        "disposition": submission.disposition.as_str(),
    });
    output
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct RetainedStorageRecord {
    category: String,
    reason: String,
    owner: String,
    run_id: Option<String>,
    liveness: String,
    age: String,
    age_seconds: Option<u64>,
    size_bytes: u64,
    reference: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct RetainedStorageAggregate {
    key: String,
    count: usize,
    size_bytes: u64,
    /// Number of distinct keys folded into this synthetic `other` row.
    #[serde(skip_serializing_if = "Option::is_none")]
    omitted_keys: Option<usize>,
}

/// Liveness assigned to storage a cleanup category would reclaim on its next
/// apply. Every other liveness value describes storage cleanup is holding on
/// to, which is what `retained_count`/`retained_bytes` total.
const LIVENESS_RECLAIMABLE: &str = "reclaimable";

#[derive(Debug, Serialize)]
struct RetainedStorageReport {
    command: &'static str,
    mode: &'static str,
    inspected_count: usize,
    retained_count: usize,
    retained_bytes: u64,
    /// Inspected storage a cleanup category would reclaim on its next apply.
    /// Kept separate from the retained totals so "cleanup cannot free this" and
    /// "cleanup has not freed this yet" are never added together.
    reclaimable_count: usize,
    reclaimable_bytes: u64,
    by_category: Vec<RetainedStorageAggregate>,
    by_reason: Vec<RetainedStorageAggregate>,
    by_owner: Vec<RetainedStorageAggregate>,
    by_liveness: Vec<RetainedStorageAggregate>,
    by_age: Vec<RetainedStorageAggregate>,
    largest_examples: Vec<RetainedStorageRecord>,
    continuation: Option<String>,
    /// `false` when a source inventory reached its bounded page before every
    /// record could be accounted for. Aggregates then describe only this page.
    totals_complete: bool,
    /// Controller scratch rows excluded from byte totals, but included in counts.
    controller_scratch_unknown_size_count: usize,
    source_continuations: Vec<String>,
    safe_next_commands: Vec<String>,
    sqlite: RetainedStorageSqlite,
    /// Added in #9824. Existing lifecycle aggregates above retain their
    /// historical meaning; this is the direct filesystem reconciliation view.
    filesystem: RetainedStorageFilesystem,
}

#[derive(Debug, Serialize)]
struct RetainedStorageSqlite {
    path: String,
    exists: bool,
    size_bytes: u64,
    compaction: &'static str,
}

#[derive(Debug, Serialize)]
struct RetainedStorageFilesystem {
    inventory_completeness: &'static str,
    /// Suggested manual follow-up; deliberately not a resumable continuation.
    actionable_next_step: Option<&'static str>,
    /// The Homeboy **data** root. `reconciliation` balances this walk against
    /// the non-external `top_level` entries.
    root: RetainedStorageFilesystemUsage,
    /// The Homeboy **config** root (#11126). Frequently a different volume from
    /// the data root, and previously never probed at all, so the one report
    /// whose job is "where did my disk go" could describe a healthy system
    /// while the volume holding it was full.
    config_root: RetainedStorageFilesystemUsage,
    top_level: Vec<RetainedStorageFilesystemEntry>,
    #[serde(skip_serializing_if = "is_zero")]
    omitted_top_level_count: usize,
    reconciliation: RetainedStorageReconciliation,
    accounting_notes: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct RetainedStorageFilesystemUsage {
    path: String,
    exists: bool,
    apparent_bytes: u64,
    physical_bytes: u64,
}

#[derive(Debug, Serialize)]
struct RetainedStorageFilesystemEntry {
    path: String,
    category: &'static str,
    classification: &'static str,
    apparent_bytes: u64,
    physical_bytes: u64,
    cleanup_or_status_command: &'static str,
    largest_examples: Vec<RetainedStorageFilesystemUsage>,
    #[serde(skip_serializing_if = "is_zero")]
    omitted_example_count: usize,
    inventory_completeness: &'static str,
}

#[derive(Debug, Serialize)]
struct RetainedStorageReconciliation {
    top_level_apparent_bytes: u64,
    top_level_physical_bytes: u64,
    apparent_difference_bytes: u64,
    physical_difference_bytes: u64,
    apparent_difference_direction: &'static str,
    physical_difference_direction: &'static str,
}

fn bounded_retained_storage_report(args: CleanupRetainedStorageArgs) -> CmdResult<Value> {
    observe_cleanup(
        || {
            homeboy_engine_primitives::phase_timing::PhaseTimer::current()
                .time_with_outcome::<_, homeboy::core::Error>(
                    "cleanup.retained_storage",
                    || retained_storage_child_report(args),
                    |(_, code)| *code != 0,
                )
        },
        |(_, code)| *code != 0,
    )
}

fn retained_storage_child_report(args: CleanupRetainedStorageArgs) -> CmdResult<Value> {
    const CATEGORY: &str = "retained_storage";
    if cfg!(test) || std::env::var(CLEANUP_CATEGORY_CHILD_ENV).ok().as_deref() == Some(CATEGORY) {
        // Its supervisor (or the test) owns the deadline.
        run_cleanup_category_fixture(CATEGORY, None)?;
        return retained_storage_report(args)
            .and_then(|output| {
                serde_json::to_value(output).map_err(|error| {
                    homeboy::core::Error::internal_json(
                        error.to_string(),
                        Some("serialize retained storage report".to_string()),
                    )
                })
            })
            .map(|output| (output, 0));
    }

    let timeout = cleanup_category_timeout(cleanup_category_budget(true), None)
        .saturating_sub(CLEANUP_CHILD_TERMINATION_ALLOWANCE);
    let executable = std::env::current_exe().map_err(|error| {
        homeboy::core::Error::internal_io(
            error.to_string(),
            Some("resolve retained-storage executable".to_string()),
        )
    })?;
    let mut process = Command::new(executable);
    process
        .args([
            "--placement",
            "local",
            "cleanup",
            "retained-storage",
            "--limit",
            &args.limit.to_string(),
        ])
        .env(CLEANUP_CATEGORY_CHILD_ENV, CATEGORY)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cursor) = &args.cursor {
        process.args(["--cursor", cursor]);
    }
    if args.verbose {
        process.arg("--verbose");
    }
    let evidence = spool_full_cleanup_evidence(&mut process, args.verbose).map_err(|error| {
        homeboy::core::Error::internal_io(
            error.to_string(),
            Some("spool retained-storage evidence".to_string()),
        )
    })?;
    homeboy::core::engine::command::isolate_process_tree(&mut process);
    let mut last_progress = None;
    let mut child = process.spawn().map_err(|error| {
        homeboy::core::Error::internal_io(
            error.to_string(),
            Some("start retained-storage inventory".to_string()),
        )
    })?;
    let supervised = homeboy::core::engine::command::wait_with_bounded_output_supervised(
        &mut child,
        CLEANUP_CATEGORY_OUTPUT_LIMIT,
        timeout,
        cleanup_category_heartbeat(),
        || false,
        |elapsed, tail| {
            let progress = tail
                .lines()
                .last()
                .map(str::trim)
                .filter(|line| !line.is_empty());
            if let Some(progress) = progress {
                last_progress = Some(progress.to_string());
            }
            eprintln!(
                "[cleanup category={CATEGORY} phase=running remaining_ms={}] {}",
                timeout.saturating_sub(elapsed).as_millis(),
                progress.unwrap_or("waiting for retained-storage evidence")
            );
            Ok(())
        },
    )
    .map_err(|error| {
        homeboy::core::Error::internal_io(
            error.to_string(),
            Some("supervise retained-storage inventory".to_string()),
        )
    })?;
    if supervised.termination
        != homeboy::core::engine::command::SupervisedCommandTermination::Completed
    {
        return Ok((
            serde_json::json!({
                "command": "cleanup.retained_storage",
                "status": "partial_failure",
                "outcome": "timed_out",
                "inventory_completeness": "partial",
                "timeout_ms": timeout.as_millis(),
                "last_progress": last_progress,
                "continuation_command": format!("homeboy cleanup retained-storage --limit {}", args.limit),
                "failure": {
                    "code": "cleanup.category_timeout",
                    "message": "retained-storage inventory exceeded its deadline",
                    "retryable": true,
                },
            }),
            1,
        ));
    }
    let envelope =
        parse_cleanup_child_evidence(evidence, &supervised.output.stdout).map_err(|error| {
            homeboy::core::Error::internal_json(
                error.to_string(),
                Some("parse retained-storage child evidence".to_string()),
            )
        })?;
    let output = envelope.get("data").cloned().ok_or_else(|| {
        homeboy::core::Error::internal_unexpected(
            "retained-storage child returned no structured data",
        )
    })?;
    Ok((output, supervised.output.status.code().unwrap_or(1)))
}

fn retained_storage_report(
    args: CleanupRetainedStorageArgs,
) -> homeboy::core::Result<RetainedStorageReport> {
    let mut records = Vec::new();
    // The report reads the same resolved policy the delete paths use, so an
    // operator cannot be shown a window cleanup would not actually apply.
    retained_storage_progress("shared_cargo_targets");
    let policy = cleanup::resolve_cleanup_policy(CleanupPolicyOverrides::default())?;
    let cargo = cleanup::shared_cargo_target_inventory(
        None,
        std::time::SystemTime::now(),
        policy.shared_store_min_age(),
        policy.shared_store_lease_ttl(),
    )?;
    for store in cargo {
        let reason = if store
            .reasons
            .iter()
            .any(|reason| reason.starts_with("skipped:"))
        {
            store.reasons.join(", ")
        } else if store.reasons.iter().any(|reason| reason == "active_lease") {
            "active lease".to_string()
        } else if !store
            .reasons
            .iter()
            .any(|reason| reason == "age_expired" || reason == "orphaned_explicit_registration")
        {
            "within age and size budget".to_string()
        } else {
            continue;
        };
        let liveness = if reason == "active lease" {
            "active"
        } else {
            "unknown"
        };
        records.push(RetainedStorageRecord {
            category: "shared_cargo_targets".to_string(),
            reason,
            owner: store
                .owner
                .unwrap_or_else(|| "unknown/unmanaged".to_string()),
            run_id: None,
            liveness: liveness.to_string(),
            age: "unknown".to_string(),
            age_seconds: None,
            size_bytes: store.size_bytes,
            reference: store.path,
        });
    }

    retained_storage_progress("controller_scratch");
    let mut controller_scratch_unknown_size_count = 0;
    for resource in homeboy::agents::controller_scratch::retained_storage_inventory()? {
        controller_scratch_unknown_size_count += usize::from(resource.size_bytes.is_none());
        records.push(RetainedStorageRecord {
            category: "controller_scratch".to_string(),
            reason: resource.reason,
            owner: format!("pid {}", resource.owner_pid),
            run_id: Some(resource.run_id),
            liveness: resource.liveness,
            age: resource
                .age_seconds
                .map(age_bucket)
                .unwrap_or_else(|| "unknown".to_string()),
            age_seconds: resource.age_seconds,
            size_bytes: resource.size_bytes.unwrap_or(0),
            reference: format!("{} (task {})", resource.path, resource.task_id),
        });
    }
    for recovery in homeboy::agents::controller_scratch::recovery_retained_storage_inventory()? {
        controller_scratch_unknown_size_count += usize::from(recovery.size_bytes.is_none());
        records.push(RetainedStorageRecord {
            category: "controller_scratch_recovery".to_string(),
            reason: recovery.state.reason().to_string(),
            owner: "controller-scratch".to_string(),
            run_id: Some(recovery.run_id),
            liveness: recovery.state.liveness().to_string(),
            age: age_bucket(recovery.age_seconds),
            age_seconds: Some(recovery.age_seconds),
            size_bytes: recovery.size_bytes.unwrap_or(0),
            reference: recovery.path,
        });
    }

    retained_storage_progress("runtime_tmp");
    let runtime_tmp =
        engine::temp::cleanup_runtime_tmp_bounded(engine::temp::RuntimeTempCleanupOptions {
            apply: false,
            older_than_days: policy.runtime_tmp_days,
            managed_older_than_days: None,
            prefix: None,
            // Retained-storage is an operator report, not an unbounded disk
            // walk. It shares the cleanup record budget and names a cursor for
            // the next runtime-temp page below.
            limit: policy.scan_limit(),
            run_max_bytes: policy.runtime_run_max_bytes,
            run_max_count: policy.runtime_run_max_count,
            cursor: None,
            deadline: None,
        })?;
    let runtime_tmp_continuation = runtime_tmp.next_cursor.as_ref().map(|cursor| {
        format!(
            "homeboy cleanup --include runtime-tmp --cursor {}",
            posix_quote_arg(cursor)
        )
    });
    records.extend(
        runtime_tmp
            .rows
            .into_iter()
            .map(runtime_tmp_retained_record),
    );

    retained_storage_progress("artifact_roots");
    records.extend(artifact_root_records(policy)?);

    let database_path = homeboy::core::observation::store::database_path()?;
    let metadata = std::fs::metadata(&database_path).ok();
    let sqlite = RetainedStorageSqlite {
        path: database_path.display().to_string(),
        exists: metadata.is_some(),
        size_bytes: metadata.as_ref().map_or(0, std::fs::Metadata::len),
        compaction:
            "SQLite compaction is explicitly delegated to an operator-managed VACUUM workflow.",
    };
    if sqlite.exists {
        records.push(RetainedStorageRecord {
            category: "sqlite_observation_store".to_string(),
            // Explicitly scoped: this is the index, not the bytes it indexes.
            // Artifact payloads are accounted for by the artifact-root
            // categories above and dwarf the database itself.
            reason: "durable lifecycle database (index only, not indexed artifact bytes); compaction delegated".to_string(),
            owner: "homeboy".to_string(),
            run_id: None,
            liveness: "managed".to_string(),
            age: "unknown".to_string(),
            age_seconds: None,
            size_bytes: sqlite.size_bytes,
            reference: sqlite.path.clone(),
        });
    }

    retained_storage_progress("filesystem_reconciliation");
    let filesystem = retained_storage_filesystem_inventory()?;
    let mut report = build_retained_storage_report(
        records,
        if args.verbose { usize::MAX } else { args.limit },
        args.cursor.as_deref(),
        sqlite,
        filesystem,
    );
    report.controller_scratch_unknown_size_count = controller_scratch_unknown_size_count;
    if controller_scratch_unknown_size_count > 0
        || report.filesystem.inventory_completeness == "partial"
    {
        report.totals_complete = false;
    }
    if let Some(command) = runtime_tmp_continuation {
        report.totals_complete = false;
        report.source_continuations.push(command);
    }
    Ok(report)
}

fn retained_storage_progress(source: &str) {
    eprintln!("HOMEBOY_PROGRESS {{\"phase\":\"retained_storage\",\"current\":\"{source}\"}}");
}

fn runtime_tmp_retained_record(row: engine::temp::RuntimeTempCleanupRow) -> RetainedStorageRecord {
    let liveness = if row
        .protection_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("is running"))
    {
        "active"
    } else if row.owner_state.as_deref() == Some("active") {
        "stale"
    } else if row.owner_id.is_none() {
        "external_unknown"
    } else {
        "terminal"
    };
    let owner = match (row.producer.as_deref(), row.owner_id.as_deref()) {
        (Some(producer), Some(owner_id)) => format!("{producer} ({owner_id})"),
        (None, Some(owner_id)) => owner_id.to_string(),
        (_, None) => "external/unattributed".to_string(),
    };
    RetainedStorageRecord {
        category: "runtime_tmp".to_string(),
        reason: format!(
            "{}; cleanup: homeboy cleanup --include runtime-tmp",
            row.reason
        ),
        owner,
        run_id: row.run_id,
        liveness: liveness.to_string(),
        age: row
            .age_seconds
            .map(age_bucket)
            .unwrap_or_else(|| "unknown".to_string()),
        age_seconds: row.age_seconds,
        size_bytes: row.size_bytes,
        reference: row.path,
    }
}

fn retained_storage_filesystem_inventory() -> homeboy::core::Result<RetainedStorageFilesystem> {
    // One resolution for the whole report. The data, config, and artifact roots
    // are compared against each other below (`starts_with` containment decides
    // what is double-counted), so three independent resolutions could have
    // described three different installations and reported a disjoint pair as
    // nested — or the reverse.
    //
    // The shared Cargo target store stays outside the trio on purpose: it is a
    // content-addressed cache keyed to the real machine, not to a Homeboy home.
    let roots = homeboy::core::paths::PathRoots::from_environment()?;
    let cargo_target_root = cleanup::shared_cargo_target_root()?;
    retained_storage_filesystem_inventory_for(
        roots.data().to_path_buf(),
        roots.config().to_path_buf(),
        roots.artifacts().to_path_buf(),
        cargo_target_root,
    )
}

fn retained_storage_filesystem_inventory_for(
    root: PathBuf,
    config_root: PathBuf,
    artifact_root: PathBuf,
    cargo_target_root: PathBuf,
) -> homeboy::core::Result<RetainedStorageFilesystem> {
    let mut budget = FilesystemScanBudget::default();
    let root_usage = filesystem_usage_with_budget(&root, &mut budget)?;
    let config_root_usage = filesystem_usage_with_budget(&config_root, &mut budget)?;
    let mut top_level = Vec::new();
    if root.exists() {
        for entry in std::fs::read_dir(&root).map_err(|error| {
            homeboy::core::Error::internal_io(
                error.to_string(),
                Some(format!("read Homeboy storage root {}", root.display())),
            )
        })? {
            if budget.exhausted() {
                break;
            }
            let entry = entry.map_err(|error| {
                homeboy::core::Error::internal_io(
                    error.to_string(),
                    Some(format!("read Homeboy storage root {}", root.display())),
                )
            })?;
            top_level.push(filesystem_entry_with_budget(entry.path(), &mut budget)?);
        }
    }

    // The config root is a second Homeboy volume, not a second copy of the
    // first. It holds `rigs/{id}.state/logs/` (unbounded append), `backups/`,
    // `rig-packages/`, `runner-sessions/`,
    // `runner-lease-evidence/`, `runner-job-execution-context/`, and
    // `preview-ingress/routes/`. Before #11126 it was never probed, so this
    // report described a healthy system during the 2026-07-29 outage.
    //
    // Double-counting is a containment question, not a same-filesystem
    // question: two roots sharing a device still occupy disjoint inodes, so the
    // guard is the same `starts_with` containment test the other external roots
    // below already use, applied in both directions (`HOMEBOY_DATA_DIR` can be
    // pointed at, or inside, the config root).
    let config_root_is_nested = config_root.starts_with(&root) || root.starts_with(&config_root);
    if !config_root_is_nested {
        top_level.push(filesystem_entry_with_category(
            config_root.clone(),
            "config_root",
            "managed/external",
            "homeboy cleanup",
            &mut budget,
        )?);
    }

    // An explicit artifact root can live on a separate volume. It is still a
    // Homeboy store, but cannot be reconciled into the data-root totals.
    if !artifact_root.starts_with(&root) {
        top_level.push(filesystem_entry_with_category(
            artifact_root,
            "artifacts",
            "managed/external",
            "homeboy cleanup --include terminal-runs",
            &mut budget,
        )?);
    }
    if !cargo_target_root.starts_with(&root) {
        top_level.push(filesystem_entry_with_category(
            cargo_target_root,
            "shared_cargo_targets",
            "managed/external",
            "homeboy cleanup --include shared-cargo-targets",
            &mut budget,
        )?);
    }
    top_level.sort_unstable_by(|left, right| {
        right
            .physical_bytes
            .cmp(&left.physical_bytes)
            .then_with(|| left.path.cmp(&right.path))
    });

    let apparent_total = top_level
        .iter()
        .filter(|entry| entry.classification != "managed/external")
        .map(|entry| entry.apparent_bytes)
        .sum();
    let physical_total = top_level
        .iter()
        .filter(|entry| entry.classification != "managed/external")
        .map(|entry| entry.physical_bytes)
        .sum();
    let partial = budget.exhausted()
        || root_usage.truncated
        || config_root_usage.truncated
        || top_level
            .iter()
            .any(|entry| entry.inventory_completeness == "partial");
    Ok(RetainedStorageFilesystem {
        inventory_completeness: if partial { "partial" } else { "complete" },
        actionable_next_step: partial.then_some("Inspect the largest listed stores with `du -xhd 1 <path>` and use the listed Homeboy cleanup command after reviewing its plan."),
        root: RetainedStorageFilesystemUsage {
            path: root.display().to_string(),
            exists: root.exists(),
            apparent_bytes: root_usage.apparent_bytes,
            physical_bytes: root_usage.physical_bytes,
        },
        config_root: RetainedStorageFilesystemUsage {
            path: config_root.display().to_string(),
            exists: config_root.exists(),
            apparent_bytes: config_root_usage.apparent_bytes,
            physical_bytes: config_root_usage.physical_bytes,
        },
        top_level,
        omitted_top_level_count: 0,
        reconciliation: RetainedStorageReconciliation {
            top_level_apparent_bytes: apparent_total,
            top_level_physical_bytes: physical_total,
            apparent_difference_bytes: root_usage.apparent_bytes.abs_diff(apparent_total),
            physical_difference_bytes: root_usage.physical_bytes.abs_diff(physical_total),
            apparent_difference_direction: difference_direction(root_usage.apparent_bytes, apparent_total),
            physical_difference_direction: difference_direction(root_usage.physical_bytes, physical_total),
        },
        accounting_notes: vec![
            "Apparent bytes sum file lengths; physical bytes sum allocated filesystem blocks.",
            "Sparse files can have greater apparent than physical bytes.",
            "Root totals de-duplicate hard-linked inodes; independently measured top-level stores can count a cross-store hard link more than once.",
            "The root directory's own metadata and filesystem allocation granularity can leave a small reconciliation difference.",
            "Symlinks are measured as links and are not followed.",
            "`reconciliation` balances the data root only. `managed/external` entries — including the config root — are measured and listed but are deliberately excluded from those totals, because they are not part of the data-root walk they would be reconciled against.",
            "The config root is probed as a separate volume. It is omitted from `top_level` only when it contains, or is contained by, the data root; roots that merely share a filesystem occupy disjoint inodes and are not double-counted.",
        ],
    })
}

fn difference_direction(root: u64, top_level: u64) -> &'static str {
    match root.cmp(&top_level) {
        std::cmp::Ordering::Equal => "equal",
        std::cmp::Ordering::Greater => "root_greater",
        std::cmp::Ordering::Less => "top_level_greater",
    }
}

#[cfg(test)]
fn filesystem_entry(path: PathBuf) -> homeboy::core::Result<RetainedStorageFilesystemEntry> {
    filesystem_entry_with_budget(path, &mut FilesystemScanBudget::default())
}

fn filesystem_entry_with_budget(
    path: PathBuf,
    budget: &mut FilesystemScanBudget,
) -> homeboy::core::Result<RetainedStorageFilesystemEntry> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let (category, classification, command) = match name {
        "artifacts" => (
            "artifacts",
            "managed",
            "homeboy cleanup --include terminal-runs",
        ),
        homeboy::core::paths::CARGO_TARGETS_STORE => (
            "shared_cargo_targets",
            "managed/shared",
            "homeboy cleanup --include shared-cargo-targets",
        ),
        homeboy::core::paths::CONTROLLER_SCRATCH_STORE => (
            "controller_scratch",
            "managed",
            "homeboy cleanup --include controller-scratch",
        ),
        homeboy::core::paths::OBSERVATION_DB_FILENAME => (
            "sqlite_observation_store",
            "managed",
            "operator-managed SQLite VACUUM",
        ),
        name if is_superseded_observation_store(name) => (
            "superseded_observation_store",
            "superseded",
            "remove once no Homeboy binary on that schema uses this data root",
        ),
        _ => (
            "unknown_storage",
            "unknown/unmanaged",
            "inspect path ownership before removal",
        ),
    };
    filesystem_entry_with_category(path, category, classification, command, budget)
}

/// Observation stores from other schema versions: the unversioned
/// `homeboy.sqlite` (schema 28 and older) and `homeboy-v<N>.sqlite`.
fn is_superseded_observation_store(name: &str) -> bool {
    name == "homeboy.sqlite"
        || name
            .strip_prefix("homeboy-v")
            .and_then(|rest| rest.strip_suffix(".sqlite"))
            .is_some_and(|version| {
                !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit())
            })
}

fn filesystem_entry_with_category(
    path: PathBuf,
    category: &'static str,
    classification: &'static str,
    command: &'static str,
    budget: &mut FilesystemScanBudget,
) -> homeboy::core::Result<RetainedStorageFilesystemEntry> {
    let usage = filesystem_usage_with_budget(&path, budget)?;
    Ok(RetainedStorageFilesystemEntry {
        path: path.display().to_string(),
        category,
        classification,
        apparent_bytes: usage.apparent_bytes,
        physical_bytes: usage.physical_bytes,
        cleanup_or_status_command: command,
        largest_examples: largest_children_with_budget(&path, budget)?,
        omitted_example_count: 0,
        inventory_completeness: if usage.truncated {
            "partial"
        } else {
            "complete"
        },
    })
}

#[derive(Default)]
struct FilesystemUsage {
    apparent_bytes: u64,
    physical_bytes: u64,
    truncated: bool,
}

const RETAINED_STORAGE_FILESYSTEM_ENTRY_BUDGET: usize = 20_000;

#[derive(Default)]
struct FilesystemScanBudget {
    visited: usize,
}

impl FilesystemScanBudget {
    fn exhausted(&self) -> bool {
        self.visited >= RETAINED_STORAGE_FILESYSTEM_ENTRY_BUDGET
    }
}

#[cfg(test)]
fn filesystem_usage(path: &Path) -> homeboy::core::Result<FilesystemUsage> {
    filesystem_usage_with_budget(path, &mut FilesystemScanBudget::default())
}

fn filesystem_usage_with_budget(
    path: &Path,
    budget: &mut FilesystemScanBudget,
) -> homeboy::core::Result<FilesystemUsage> {
    use homeboy::core::cleanup::path_usage::{measure_path, PathUsageOptions};

    let measured = measure_path(
        path,
        PathUsageOptions {
            dedupe_hard_links: true,
            visit_budget: Some(
                RETAINED_STORAGE_FILESYSTEM_ENTRY_BUDGET.saturating_sub(budget.visited),
            ),
            ..Default::default()
        },
    );
    let measured = match measured {
        Ok(measured) => measured,
        Err(_) if !path.exists() => return Ok(FilesystemUsage::default()),
        Err(error) => return Err(error),
    };
    budget.visited = budget.visited.saturating_add(measured.visited);
    Ok(FilesystemUsage {
        apparent_bytes: measured.usage.logical_bytes,
        physical_bytes: measured.usage.allocated_bytes,
        truncated: !measured.pending.is_empty(),
    })
}

fn largest_children_with_budget(
    path: &Path,
    budget: &mut FilesystemScanBudget,
) -> homeboy::core::Result<Vec<RetainedStorageFilesystemUsage>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(homeboy::core::Error::internal_io(error.to_string(), None)),
    };
    if !metadata.file_type().is_dir() {
        return Ok(Vec::new());
    }
    let mut children = Vec::new();
    for entry in std::fs::read_dir(path)
        .map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?
    {
        if budget.exhausted() {
            break;
        }
        let entry =
            entry.map_err(|error| homeboy::core::Error::internal_io(error.to_string(), None))?;
        let usage = filesystem_usage_with_budget(&entry.path(), budget)?;
        children.push(RetainedStorageFilesystemUsage {
            path: entry.path().display().to_string(),
            exists: true,
            apparent_bytes: usage.apparent_bytes,
            physical_bytes: usage.physical_bytes,
        });
    }
    children.sort_unstable_by(|left, right| {
        right
            .physical_bytes
            .cmp(&left.physical_bytes)
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(children)
}

/// Account for the artifact root — the product's primary output store.
///
/// `cleanup retained-storage` used to accumulate from five sources and never
/// reach `artifacts::root()`, so the one command whose purpose is "where did my
/// disk go" was blind to the largest store on the box (#10316).
///
/// Every producer here runs its category planner with `apply: false`. These are
/// read-only plans: nothing in this function deletes, and none of the reported
/// sizes are used as a deletion predicate by anyone. Bytes a planner would
/// reclaim are reported as [`LIVENESS_RECLAIMABLE`] so they are never summed
/// into the "cleanup cannot free this" total.
fn artifact_root_records(
    policy: CleanupPolicy,
) -> homeboy::core::Result<Vec<RetainedStorageRecord>> {
    let mut records = Vec::new();

    let persisted = runs_service::cleanup_persisted_artifacts(PersistedArtifactCleanupOptions {
        apply: false,
        age_policy: TerminalRunAgePolicy::configured(policy.terminal_run_days),
        run_id: None,
        kind: None,
        artifact_type: None,
        run_kind: None,
        component_id: None,
        limit: policy.limit,
    })?;
    let artifact_root = persisted.artifact_root.display().to_string();
    for row in persisted.rows {
        // Only `remove` rows carry a measured size; `skip` rows are classified
        // before any measurement happens. Reporting a zero-byte row for every
        // protected artifact would bury the real answer, so retained rows are
        // summarized as one counted record instead of one row each.
        if row.action != "remove" {
            continue;
        }
        let owner = row
            .component_id
            .clone()
            .unwrap_or_else(|| format!("run kind {}", row.run_kind));
        records.push(RetainedStorageRecord {
            category: "persisted_run_artifacts".to_string(),
            reason: row.reason,
            owner,
            run_id: Some(row.run_id),
            liveness: LIVENESS_RECLAIMABLE.to_string(),
            age: "unknown".to_string(),
            age_seconds: None,
            size_bytes: row.size_bytes,
            reference: format!("{artifact_root}/{}", row.path),
        });
    }
    let protected = persisted.skipped_count;
    if protected > 0 {
        records.push(RetainedStorageRecord {
            category: "persisted_run_artifacts".to_string(),
            reason: format!(
                "{protected} artifact(s) protected by an active, unknown, remote, or unsafe-path run; bytes not measured"
            ),
            owner: "homeboy".to_string(),
            run_id: None,
            liveness: "lifecycle_pinned".to_string(),
            age: "unknown".to_string(),
            age_seconds: None,
            // Advisory-signal rule: an unmeasured size is reported as zero and
            // never inferred. It must not move a verdict in either direction.
            size_bytes: 0,
            reference: format!("{artifact_root} (protected persisted artifacts)"),
        });
    }

    // The whole cache used to be reported as reclaimable, because the category
    // deleted all of it unconditionally. It now reports the two halves its
    // predicate actually produces (#10564): what a sweep would reclaim, and
    // what it is holding on to.
    let downloads = runs_service::cleanup_runner_downloads(RunnerDownloadCleanupOptions {
        apply: false,
        runner: None,
        run_id: None,
        limit: policy.scan_limit(),
        // A read-only report has not probed the store, so it keeps the normal
        // liveness path rather than defaulting itself into "retain everything".
        ..RunnerDownloadCleanupOptions::default()
    })?;
    let downloads_root = downloads.root.display().to_string();
    if downloads.planned_count > 0 {
        records.push(RetainedStorageRecord {
            category: "runner_downloads".to_string(),
            reason: format!(
                "{} cached runner download(s) past the fixed {}s age floor with no non-terminal owning run ({} file(s), {} directory(ies))",
                downloads.planned_count,
                downloads.min_age_seconds,
                downloads.file_count,
                downloads.directory_count
            ),
            owner: "homeboy".to_string(),
            run_id: None,
            liveness: LIVENESS_RECLAIMABLE.to_string(),
            age: age_bucket(downloads.min_age_seconds),
            age_seconds: Some(downloads.min_age_seconds),
            size_bytes: downloads.planned_size_bytes,
            reference: downloads_root.clone(),
        });
    }
    if downloads.skipped_count > 0 {
        records.push(RetainedStorageRecord {
            category: "runner_downloads".to_string(),
            reason: format!(
                "{} cached runner download(s) retained: younger than the age floor, claimed by a non-terminal run, operator-owned or untagged (add --include-untagged to reap untagged caches), or not the canonical <runner>/<run> shape; bytes not measured",
                downloads.skipped_count
            ),
            owner: "homeboy".to_string(),
            run_id: None,
            liveness: "lifecycle_pinned".to_string(),
            age: "unknown".to_string(),
            age_seconds: None,
            // Advisory-signal rule: retained entries are deliberately not
            // measured, so a zero here is "not measured", never "empty".
            size_bytes: 0,
            reference: format!("{downloads_root} (retained runner downloads)"),
        });
    }

    let orphaned =
        runs_service::cleanup_orphaned_artifact_bytes(OrphanedArtifactBytesCleanupOptions {
            apply: false,
            limit: policy.scan_limit(),
        })?;
    if orphaned.planned_count > 0 {
        records.push(RetainedStorageRecord {
            category: "orphaned_artifact_bytes".to_string(),
            reason: format!(
                "{} crash-residue path(s) past the fixed {}s age floor",
                orphaned.planned_count, orphaned.min_age_seconds
            ),
            owner: "homeboy".to_string(),
            run_id: None,
            liveness: LIVENESS_RECLAIMABLE.to_string(),
            age: age_bucket(orphaned.min_age_seconds),
            age_seconds: Some(orphaned.min_age_seconds),
            size_bytes: orphaned.planned_size_bytes,
            reference: format!(
                "{} (orphaned artifact bytes)",
                orphaned.artifact_root.display()
            ),
        });
    }

    Ok(records)
}

fn build_retained_storage_report(
    mut records: Vec<RetainedStorageRecord>,
    limit: usize,
    cursor: Option<&str>,
    sqlite: RetainedStorageSqlite,
    mut filesystem: RetainedStorageFilesystem,
) -> RetainedStorageReport {
    filesystem.omitted_top_level_count = filesystem.top_level.len().saturating_sub(limit);
    filesystem.top_level.truncate(limit);
    // Share the child-example budget across stores so nested detail grows
    // linearly with the requested limit, not with its square.
    let mut stores_with_examples = filesystem
        .top_level
        .iter()
        .filter(|entry| !entry.largest_examples.is_empty())
        .count();
    let mut remaining_examples = limit;
    for entry in &mut filesystem.top_level {
        if entry.largest_examples.is_empty() {
            continue;
        }
        let shown = remaining_examples
            .div_ceil(stores_with_examples)
            .min(entry.largest_examples.len());
        entry.omitted_example_count = entry.largest_examples.len() - shown;
        entry.largest_examples.truncate(shown);
        remaining_examples -= shown;
        stores_with_examples -= 1;
    }
    records.sort_by(|left, right| {
        right
            .size_bytes
            .cmp(&left.size_bytes)
            .then_with(|| left.reference.cmp(&right.reference))
    });
    let inspected_count = records.len();
    let (reclaimable, retained): (Vec<_>, Vec<_>) = records
        .iter()
        .partition(|record| record.liveness == LIVENESS_RECLAIMABLE);
    let retained_count = retained.len();
    let retained_bytes = retained.iter().map(|record| record.size_bytes).sum();
    let reclaimable_count = reclaimable.len();
    let reclaimable_bytes = reclaimable.iter().map(|record| record.size_bytes).sum();
    let start = cursor
        .and_then(|cursor| records.iter().position(|record| record.reference == cursor))
        .map_or(0, |index| index + 1);
    let examples: Vec<_> = records.iter().skip(start).take(limit).cloned().collect();
    let continuation = (start + examples.len() < records.len()).then(|| {
        let cursor = examples.last().expect("continuation requires an example");
        format!(
            "homeboy cleanup retained-storage --limit {} --cursor {}",
            limit,
            posix_quote_arg(&cursor.reference)
        )
    });
    RetainedStorageReport {
        command: "cleanup.retained_storage",
        mode: "report",
        inspected_count,
        retained_count,
        retained_bytes,
        reclaimable_count,
        reclaimable_bytes,
        by_category: aggregate_retained(&records, limit, |record| record.category.clone()),
        by_reason: aggregate_retained(&records, limit, |record| record.reason.clone()),
        by_owner: aggregate_retained(&records, limit, |record| match &record.run_id {
            Some(run_id) => format!("{} (run {run_id})", record.owner),
            None => record.owner.clone(),
        }),
        by_liveness: aggregate_retained(&records, limit, |record| record.liveness.clone()),
        by_age: aggregate_retained(&records, limit, |record| record.age.clone()),
        largest_examples: examples,
        continuation,
        totals_complete: true,
        controller_scratch_unknown_size_count: 0,
        source_continuations: Vec::new(),
        // One entry per category this report can account for. Omitting the
        // artifact-root categories used to leave an operator staring at bytes
        // the report itself could not name a reclaim command for.
        safe_next_commands: vec![
            "homeboy cleanup --include runtime-tmp".to_string(),
            "homeboy cleanup --include controller-scratch".to_string(),
            "homeboy cleanup --include shared-cargo-targets".to_string(),
            "homeboy cleanup --include terminal-runs".to_string(),
            "homeboy cleanup --include runner-downloads".to_string(),
            "homeboy cleanup --include orphaned-artifact-bytes".to_string(),
        ],
        sqlite,
        filesystem,
    }
}

fn aggregate_retained(
    records: &[RetainedStorageRecord],
    limit: usize,
    key: impl Fn(&RetainedStorageRecord) -> String,
) -> Vec<RetainedStorageAggregate> {
    let mut totals: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    for record in records {
        let entry = totals.entry(key(record)).or_default();
        entry.0 += 1;
        entry.1 += record.size_bytes;
    }
    let mut rows: Vec<_> = totals
        .into_iter()
        .map(|(key, (count, size_bytes))| RetainedStorageAggregate {
            key,
            count,
            size_bytes,
            omitted_keys: None,
        })
        .collect();
    rows.sort_unstable_by(|left, right| {
        right
            .size_bytes
            .cmp(&left.size_bytes)
            .then_with(|| right.count.cmp(&left.count))
            .then_with(|| left.key.cmp(&right.key))
    });
    if rows.len() > limit {
        let omitted = rows.split_off(limit - 1);
        rows.push(RetainedStorageAggregate {
            key: "other".to_string(),
            omitted_keys: Some(omitted.len()),
            count: omitted.iter().map(|row| row.count).sum(),
            size_bytes: omitted.iter().map(|row| row.size_bytes).sum(),
        });
    }
    rows
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn age_bucket(age_seconds: u64) -> String {
    match age_seconds {
        0..=3_599 => "under_1h".to_string(),
        3_600..=86_399 => "under_1d".to_string(),
        86_400..=604_799 => "under_7d".to_string(),
        _ => "7d_or_more".to_string(),
    }
}

#[derive(Debug, Serialize)]
pub struct CleanupInventoryOutput {
    pub command: &'static str,
    /// `partial_failure` means independent categories completed, but at least
    /// one category failed and can be retried through its specialist command.
    ///
    /// `partial` is the distinct, expected state where every category that ran
    /// succeeded and at least one exhausted its bounded time budget instead.
    /// That is a resumable continuation, not a fault, so it does not fail the
    /// run. Collapsing the two is what recorded byte-reclaiming sweeps as
    /// scheduler failures until `automatic-retention` auto-disabled (#12727).
    pub status: &'static str,
    pub mode: &'static str,
    pub category_count: usize,
    pub failed_category_count: usize,
    /// Categories that exhausted their time budget and must be resumed through
    /// their `continuation_command`. Counted in categories, never in resources.
    pub continuation_category_count: usize,
    /// Whether another bounded pass is required to finish the sweep. Schedulers
    /// read this to distinguish "more work remains" from "something broke".
    pub continuation_required: bool,
    /// Resources selected for removal, summed across categories.
    ///
    /// `candidate_count`, `applied_count` and `skipped_count` all count
    /// *resources*. Category-level execution success is reported separately as
    /// `applied_category_count`, so an atomic directory-level cleanup can no
    /// longer be mistaken for a partial one (#9483).
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    /// Records that require a separate reconciliation authority before cleanup
    /// can act on them. They are excluded from `candidate_count`.
    pub reconciliation_blocker_count: usize,
    /// Provider-declared native contracts that could not be executed this
    /// pass, summed across categories.
    ///
    /// Distinct from `candidate_count == 0`: a satisfied probe that found
    /// nothing reclaimable is a genuine clean result, while a nonzero count
    /// here means a declared capability is broken and reclaimable bytes
    /// behind it stay invisible until it is fixed (#14955).
    pub unsatisfied_native_contract_count: usize,
    /// Categories that executed and removed at least one resource. Counted in
    /// categories, never in resources.
    pub applied_category_count: usize,
    /// The cause of a nonzero exit, lifted from the first failed category so
    /// the command result names it instead of only nesting it (#17394).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<CleanupInventoryCategoryFailure>,
    pub estimated_bytes: u64,
    pub reclaimed_bytes: u64,
    /// Inodes summed across the categories that measure them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_inodes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reclaimed_inodes: Option<u64>,
    pub retention: CleanupRetentionManifest,
    pub categories: Vec<CleanupInventoryCategory>,
    #[serde(rename = "_homeboy_actionable")]
    pub actionable: CommandActionableMetadata,
}

/// Stable, serialized policy snapshot for a cleanup plan or apply result.
///
/// This is the resolved policy itself rather than a copy of it, so the reported
/// manifest cannot describe a window the deletion did not apply.
pub type CleanupRetentionManifest = CleanupPolicy;

#[derive(Debug, Serialize, Deserialize)]
pub struct CleanupInventoryCategory {
    pub category: String,
    pub canonical_cleanup_command: String,
    pub specialist_command: String,
    pub included: bool,
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<CleanupInventoryCategoryFailure>,
    pub outcome: String,
    pub inventory_completeness: String,
    pub timeout_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_progress: Option<String>,
    pub continuation_command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_run_ref: Option<String>,
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    pub reconciliation_blocker_count: usize,
    /// Command that reconciles at least one of this category's blockers. Absent
    /// when no available reconciliation would make progress on them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation_command: Option<String>,
    /// Provider-declared native contracts this category could not execute.
    /// See [`CleanupInventoryOutput::unsatisfied_native_contract_count`].
    pub unsatisfied_native_contract_count: usize,
    pub estimated_bytes: u64,
    pub reclaimed_bytes: u64,
    /// Inodes next to bytes, for categories that measure them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_inodes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reclaimed_inodes: Option<u64>,
    pub output: Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CleanupInventoryCategoryFailure {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
}

struct CleanupInventoryResult {
    output: Value,
    exit_code: i32,
}

const REPO_ARTIFACTS_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "repo_artifacts",
        include_arg: "repo-artifacts",
        dry_run_command: "homeboy cleanup artifacts",
        apply_command: "homeboy cleanup artifacts --apply",
    };

const TASK_WORKTREES_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "task_worktrees",
        include_arg: "task-worktrees",
        dry_run_command: "homeboy worktree cleanup --cleanup-branches",
        apply_command: "homeboy worktree cleanup --cleanup-branches --apply",
    };

const COOK_BASELINES_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "cook_baselines",
        include_arg: "cook-baselines",
        dry_run_command: "homeboy cleanup --include cook-baselines",
        apply_command: "homeboy cleanup --include cook-baselines --apply",
    };

const EXTERNAL_STORAGE_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "external_storage",
        include_arg: "external-storage",
        dry_run_command: "homeboy cleanup --include external-storage",
        apply_command: "homeboy cleanup --include external-storage --apply",
    };

const PERSISTED_RUN_ARTIFACTS_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "persisted_run_artifacts",
        include_arg: "persisted-run-artifacts",
        dry_run_command: "homeboy cleanup --include persisted-run-artifacts",
        apply_command: "homeboy cleanup --include persisted-run-artifacts --apply",
    };

/// `homeboy runs retention` was deleted in #10316. It was the one specialist
/// with no narrowing argument left — its `--apply`, `--older-than-days`, and
/// `--limit` are exactly the aggregate's, so it was a second name for one
/// operation rather than a different one. The canonical surface is the only
/// surface.
const TERMINAL_RUNS_METADATA: CleanupInventoryCategoryMetadata = CleanupInventoryCategoryMetadata {
    category: "terminal_runs",
    include_arg: "terminal-runs",
    dry_run_command: "homeboy cleanup --include terminal-runs",
    apply_command: "homeboy cleanup --include terminal-runs --apply",
};

const GATE_INPUTS_METADATA: CleanupInventoryCategoryMetadata = CleanupInventoryCategoryMetadata {
    category: "gate_inputs",
    include_arg: "gate-inputs",
    dry_run_command: "homeboy cleanup --include gate-inputs",
    apply_command: "homeboy cleanup --include gate-inputs --apply",
};

/// Crash residue under the artifact root that no database row can describe.
/// This is the only artifact-root cleanup that is not row-driven, so it is
/// scoped to the two name families a single private constructor owns rather
/// than to "anything without a row" — see
/// `runs_service::orphaned_artifact_bytes` for why a row join is unsafe here.
const ORPHANED_ARTIFACT_BYTES_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "orphaned_artifact_bytes",
        include_arg: "orphaned-artifact-bytes",
        dry_run_command: "homeboy cleanup --include orphaned-artifact-bytes",
        apply_command: "homeboy cleanup --include orphaned-artifact-bytes --apply",
    };

const RUNTIME_TMP_METADATA: CleanupInventoryCategoryMetadata = CleanupInventoryCategoryMetadata {
    category: "runtime_tmp",
    include_arg: "runtime-tmp",
    dry_run_command: "homeboy self cleanup-runtime-tmp",
    apply_command: "homeboy self cleanup-runtime-tmp --apply",
};

const REMOTE_LAB_WORKSPACES_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "remote_lab_workspaces",
        include_arg: "remote-lab-workspaces",
        dry_run_command: "homeboy runner workspace prune <runner>",
        apply_command: "homeboy runner workspace prune <runner> --apply --passes 10",
    };

const RUNNER_BINARY_CACHES_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "runner_binary_caches",
        include_arg: "runner-binary-caches",
        dry_run_command: "homeboy runner cache-prune <runner>",
        apply_command: "homeboy runner cache-prune <runner> --apply",
    };

const CONTROLLER_SCRATCH_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "controller_scratch",
        include_arg: "controller-scratch",
        dry_run_command: "homeboy cleanup --include controller-scratch",
        apply_command: "homeboy cleanup --include controller-scratch --apply",
    };

const SHARED_CARGO_TARGETS_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "shared_cargo_targets",
        include_arg: "shared-cargo-targets",
        dry_run_command: "homeboy cleanup --include shared-cargo-targets",
        apply_command: "homeboy cleanup --include shared-cargo-targets --apply",
    };

const CALLER_CARGO_TARGETS_METADATA: CleanupInventoryCategoryMetadata =
    CleanupInventoryCategoryMetadata {
        category: "caller_cargo_targets",
        include_arg: "caller-cargo-targets",
        dry_run_command: "homeboy cleanup --include caller-cargo-targets",
        apply_command: "homeboy cleanup --include caller-cargo-targets --apply",
    };

/// One slot in the unattended pass's rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutomaticRetentionPhase {
    /// Automatic artifact retention over registered workspace roots.
    RepoArtifacts,
    /// One aggregate cleanup category.
    Category(CleanupCategoryArg),
    /// The bounded, cursor-resumed shared cargo-target owner.
    CargoTargets,
    /// The bounded, cursor-resumed runtime-temp owner.
    RuntimeTmpRetention,
}

impl AutomaticRetentionPhase {
    fn name(self) -> &'static str {
        match self {
            Self::RepoArtifacts => "repo_artifacts",
            Self::Category(category) => cleanup_category_metadata(category).category,
            Self::CargoTargets => "cargo_targets",
            Self::RuntimeTmpRetention => "runtime_tmp_retention",
        }
    }
}

/// Every phase of an unattended pass, in canonical order. Each phase is in the
/// rotation and draws on the one pass budget; none runs ahead of it.
fn automatic_retention_phases() -> Vec<AutomaticRetentionPhase> {
    std::iter::once(AutomaticRetentionPhase::RepoArtifacts)
        .chain(
            CLEANUP_CATEGORY_ORDER
                .into_iter()
                .filter(|category| AUTOMATIC_RETENTION_CATEGORIES.contains(category))
                .map(AutomaticRetentionPhase::Category),
        )
        .chain([
            AutomaticRetentionPhase::CargoTargets,
            AutomaticRetentionPhase::RuntimeTmpRetention,
        ])
        .collect()
}

/// This pass's phase order: the canonical order rotated to start at the phase
/// the previous pass deferred first. An unknown or absent cursor starts at the
/// beginning.
///
/// A fixed order restarts at the same phase every pass, so a phase that drains
/// the budget starves everything after it forever. Rotating to the first
/// deferred phase means every pass starts one the previous pass did not reach.
fn automatic_retention_rotation(cursor: Option<&str>) -> Vec<AutomaticRetentionPhase> {
    let mut phases = automatic_retention_phases();
    let start = cursor
        .and_then(|cursor| phases.iter().position(|phase| phase.name() == cursor))
        .unwrap_or(0);
    phases.rotate_left(start);
    phases
}

/// Which phases this pass ran and which it deferred, and where the next pass
/// starts.
#[derive(Debug, Serialize)]
struct AutomaticRetentionRotation {
    started_at: &'static str,
    ran: Vec<&'static str>,
    deferred: Vec<&'static str>,
    /// First phase of the next pass: the first deferred phase, if any.
    next_phase: Option<&'static str>,
}

fn deferred_phase_value(reason: &str) -> Value {
    serde_json::json!({ "status": CLEANUP_PHASE_OUTCOME_DEFERRED, "reason": reason })
}

fn automatic_repo_artifacts(
    pass: &mut cleanup::AutomaticRetentionPass,
    data: &Path,
    deadline: Option<SystemTime>,
) -> homeboy::core::Result<Value> {
    let roots = homeboy::core::component::registered_base()
        .unwrap_or_default()
        .into_iter()
        .map(|component| PathBuf::from(component.local_path))
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    let cursor = pass.repo_artifacts_cursor().cloned();
    Ok(
        match cleanup::try_run_automatic_artifact_retention_in_root(data, roots, deadline, cursor) {
            Ok(Some(output)) => {
                pass.set_repo_artifacts_cursor(output.next_cursor.clone());
                let status = if output.failure_count > 0 {
                    "partial_failure"
                } else if !output.scan_complete {
                    "partial"
                } else {
                    "completed"
                };
                let mut value = serde_json::to_value(output).map_err(|error| {
                    homeboy::core::Error::internal_json(
                        error.to_string(),
                        Some("serialize automatic artifact retention".to_string()),
                    )
                })?;
                value["status"] = Value::from(status);
                value
            }
            Ok(None) => serde_json::json!({
                "status": "busy",
                "reason": "automatic artifact retention is already running",
            }),
            Err(error) => {
                serde_json::json!({ "status": "retained", "reason": cleanup_error_message(&error) })
            }
        },
    )
}

fn automatic_retention() -> CmdResult<Value> {
    let data = homeboy::core::paths::homeboy_data()?;
    let kind = cleanup::AutomaticRetentionKind::Controller;
    let state_key = kind.state_key();
    let store = homeboy::core::observation::ObservationStore::open_initialized_for_lifecycle()?;
    let Some(mut pass) = cleanup::begin_automatic_retention_pass(store, kind, SystemTime::now())?
    else {
        return Ok((
            serde_json::json!({
                "command": "cleanup.automatic_retention",
                "status": "busy",
                "state_key": state_key,
                "resume_command": "homeboy cleanup automatic-retention",
            }),
            0,
        ));
    };
    let retention = defaults::load_config().retention;
    let _residue = homeboy::core::worktree::retire_residue()?;
    let reconciliation = homeboy::agents::agent_task_service::reconcile_stale_active_runs(false)?;
    let args = || CleanupArgs {
        apply: true,
        include: AUTOMATIC_RETENTION_CATEGORIES.to_vec(),
        exclude: Vec::new(),
        // Unattended. Widening a delete predicate is an operator decision.
        include_untagged: false,
        older_than_days: None,
        runtime_tmp_managed_older_than_days: None,
        limit: None,
        // Capture the actual pass, not a replay that might see different rows.
        // Category children already spool full evidence outside their stdout cap.
        full: true,
        cursor: None,
        command: None,
    };
    // The rotation owns the whole pass budget, measured from its first phase.
    let mut budget = CleanupPassBudget::until(SystemTime::now().checked_add(Duration::from_secs(
        retention.automatic_retention_max_run_seconds,
    )));
    let rotation_order = automatic_retention_rotation(pass.cursor());
    let mut rotation = AutomaticRetentionRotation {
        started_at: rotation_order[0].name(),
        ran: Vec::new(),
        deferred: Vec::new(),
        next_phase: None,
    };
    let mut categories = Vec::new();
    let mut repo_artifacts = Value::Null;
    let mut cargo_targets = None;
    let mut cargo_targets_value = Value::Null;
    let mut runtime_tmp = Value::Null;
    for phase in rotation_order {
        let started = match phase {
            AutomaticRetentionPhase::Category(category) => {
                let mut sweep = CleanupSweep::new(args())?;
                sweep.args.cursor = automatic_category_cursor(Some(&pass), category, &sweep);
                let first = categories.len();
                let started = run_cleanup_category(&sweep, category, &mut budget, &mut categories);
                save_automatic_category_cursor(&mut pass, category, &categories[first..]);
                save_category_size(&mut pass, category, &categories);
                started
            }
            owner => {
                match budget.admit(CLEANUP_CATEGORY_MINIMUM_BUDGET) {
                    CleanupPhaseAdmission::Deferred(reason) => {
                        let deferred = deferred_phase_value(&reason);
                        match owner {
                            AutomaticRetentionPhase::RepoArtifacts => repo_artifacts = deferred,
                            AutomaticRetentionPhase::CargoTargets => cargo_targets_value = deferred,
                            _ => runtime_tmp = deferred,
                        }
                        false
                    }
                    CleanupPhaseAdmission::Run(deadline) => {
                        let deadline = cleanup_category_deadline(false, deadline);
                        match owner {
                            AutomaticRetentionPhase::RepoArtifacts => {
                                repo_artifacts =
                                    automatic_repo_artifacts(&mut pass, &data, deadline)?;
                            }
                            AutomaticRetentionPhase::CargoTargets => {
                                let output = cleanup::run_automatic_cargo_retention(deadline)?;
                                cargo_targets_value =
                                    serde_json::to_value(&output).map_err(|error| {
                                        homeboy::core::Error::internal_json(
                                            error.to_string(),
                                            Some("serialize automatic cargo retention".to_string()),
                                        )
                                    })?;
                                cargo_targets = Some(output);
                            }
                            _ => {
                                runtime_tmp = match cleanup::run_automatic_runtime_temp_retention(
                                    deadline,
                                ) {
                                    Ok(output) => {
                                        let mut value = serde_json::to_value(output.runtime_tmp)
                                            .map_err(|error| {
                                                homeboy::core::Error::internal_json(
                                                    error.to_string(),
                                                    Some("serialize automatic runtime-temp retention".into()),
                                                )
                                            })?;
                                        value["status"] = Value::from(output.status);
                                        value
                                    }
                                    Err(error) => {
                                        let category = cleanup_category_error(
                                            RUNTIME_TMP_METADATA,
                                            true,
                                            CleanupCategoryCommandOverrides::default(),
                                            || "homeboy cleanup automatic-retention".to_string(),
                                            error,
                                        );
                                        if category.failure.is_some() {
                                            serde_json::json!({
                                                "status": "retained",
                                                "reason": category.skip_reason,
                                            })
                                        } else {
                                            let mut output = category.output;
                                            output["status"] = Value::from(category.outcome);
                                            output
                                        }
                                    }
                                };
                            }
                        }
                        true
                    }
                }
            }
        };
        if started {
            rotation.ran.push(phase.name());
        } else {
            rotation.deferred.push(phase.name());
        }
    }
    rotation.next_phase = rotation.deferred.first().copied();
    let cleanup = CleanupSweep::new(args())?.finish(categories)?;
    let cleanup_exit_code = cleanup.exit_code;
    // A category that ran out of budget, or a phase deferred to the next
    // pass, leaves the aggregate resumable, not broken. Reporting that as
    // `partial` keeps the run out of the scheduler's failure count while still
    // telling the operator another pass is owed (#12727).
    let cleanup_continuation_required = cleanup.output["continuation_required"] == true
        || repo_artifacts["scan_complete"] == false
        || repo_artifacts["status"] == "busy"
        || runtime_tmp["status"] == CLEANUP_PHASE_OUTCOME_DEFERRED
        || !rotation.deferred.is_empty();
    let failure = reconciliation
        .failure_summary()
        .map(|message| {
            serde_json::json!({
                "code": "cleanup.reconciliation_failed",
                "message": message,
            })
        })
        .or_else(|| {
            cleanup
                .output
                .get("failure")
                .filter(|failure| failure.is_object())
                .cloned()
        })
        .or_else(|| retention_phase_failure(&runtime_tmp, &repo_artifacts));
    let status = if failure.is_some() || cleanup_exit_code != 0 {
        "partial_failure"
    } else if cleanup_continuation_required
        || (runtime_tmp["continuation_required"] == true
            && cargo_targets
                .as_ref()
                .is_some_and(|output| output.status == "completed"))
    {
        "partial"
    } else {
        cargo_targets
            .as_ref()
            .map_or("partial", |output| output.status)
    };
    let next_phase = rotation.next_phase.map(str::to_string);
    let output = AutomaticRetentionControllerOutput {
        command: "cleanup.automatic_retention",
        status,
        state_key,
        resume_command: "homeboy cleanup automatic-retention",
        failure,
        reconciliation,
        rotation,
        repo_artifacts,
        cleanup: serde_json::json!({
            "categories": cleanup.output,
            "cargo_targets": cargo_targets_value,
            "runtime_tmp": runtime_tmp,
        }),
    };
    let value = serde_json::to_value(&output).map_err(|error| {
        homeboy::core::Error::internal_json(
            error.to_string(),
            Some("serialize automatic retention output".to_string()),
        )
    })?;
    let exit_code = (status == "partial_failure") as i32;
    pass.finish(status, next_phase)?;
    Ok((retention_output::present(value, exit_code)?, exit_code))
}

fn retention_phase_failure(runtime_tmp: &Value, repo_artifacts: &Value) -> Option<Value> {
    let (code, message) = if runtime_tmp["status"] == "retained" {
        (
            "cleanup.runtime_tmp_retained",
            format!("runtime_tmp: {}", runtime_tmp["reason"].as_str()?),
        )
    } else if repo_artifacts["status"] == "retained" {
        (
            "cleanup.repo_artifacts_retained",
            format!("repo_artifacts: {}", repo_artifacts["reason"].as_str()?),
        )
    } else if repo_artifacts["status"] == "partial_failure" {
        let first = repo_artifacts["failed"].get(0)?;
        (
            "cleanup.repo_artifacts_failed",
            format!(
                "repo_artifacts: remove {}: {}",
                first["path"].as_str()?,
                first["error"].as_str()?
            ),
        )
    } else {
        return None;
    };
    Some(serde_json::json!({ "code": code, "message": message }))
}

fn cleanup_inventory(args: CleanupArgs) -> homeboy::core::Result<CleanupInventoryResult> {
    let mut result = cleanup_inventory_with_deadline(args, cleanup_inventory_deadline())?;
    // An interactive aggregate has no scheduler to perform its next bounded
    // pass. Do not acknowledge an incomplete mutation inventory as success
    // when there is retention work left undone: callers must receive the
    // continuation action and a non-zero exit.
    finalize_synchronous_cleanup_result(&mut result);
    Ok(result)
}

/// Force a resumable, synchronous continuation into a failing envelope —
/// unless there was nothing to reclaim and nothing broke.
///
/// `cleanup_inventory_with_deadline` already reports a bounded pass that
/// exhausted its per-category time budget as `partial` with a zero exit: it
/// is a resumable continuation, not a fault (#12727). A durable job or
/// `automatic-retention` owns its own retry cadence and can leave that
/// truthful `partial` status alone. A synchronous, one-shot caller cannot: it
/// has no scheduler of its own to perform the next bounded pass, so it must
/// still surface a non-zero exit *when retention work remains outstanding*.
///
/// But an inventory that timed out scanning categories that found zero
/// candidates, left zero reconciliation blockers, and recorded zero category
/// failures did not fail to perform retention — there was no retention work
/// pending for it to fail at. Forcing that case to `partial_failure`
/// fabricated a retention failure out of an idle sweep and drove a scheduled
/// `disk-pressure-retention` pass to 337 consecutive failures while every
/// category reported zero candidates (#14956). That degraded-coverage state
/// stays visible in `status: "partial"`, `continuation_required: true`, and
/// each category's own `outcome`/`inventory_completeness` — it is preserved,
/// just no longer reported as a scheduled-run failure.
fn finalize_synchronous_cleanup_result(result: &mut CleanupInventoryResult) {
    if result.exit_code != 0 || result.output["continuation_required"] != true {
        return;
    }
    let candidate_count = result.output["candidate_count"].as_u64().unwrap_or(0);
    let reconciliation_blocker_count = result.output["reconciliation_blocker_count"]
        .as_u64()
        .unwrap_or(0);
    if candidate_count == 0 && reconciliation_blocker_count == 0 {
        return;
    }
    result.output["status"] = Value::String("partial_failure".to_string());
    result.exit_code = 1;
}

/// Hard deadline for one `homeboy cleanup` invocation.
///
/// A sweep has no shared wall-clock cap: every selected category gets its own
/// bounded turn from [`cleanup_category_deadline`], so a category that exhausts
/// its budget stops with its continuation and the sweep moves on instead of
/// deferring every category after it (#19831). Only an isolated category child
/// inherits a hard deadline, the one its supervisor reaps it at.
fn cleanup_inventory_deadline() -> Option<SystemTime> {
    std::env::var(CLEANUP_CATEGORY_CHILD_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|milliseconds| SystemTime::now().checked_add(Duration::from_millis(milliseconds)))
}

fn cleanup_inventory_with_deadline(
    args: CleanupArgs,
    deadline: Option<SystemTime>,
) -> homeboy::core::Result<CleanupInventoryResult> {
    observe_cleanup(
        || {
            let sweep = CleanupSweep::new(args)?;
            let mut budget = CleanupPassBudget::until(deadline);
            let mut categories = Vec::new();
            for category in sweep.selected_categories() {
                run_cleanup_category(&sweep, category, &mut budget, &mut categories);
            }
            sweep.finish(categories)
        },
        |result| result.exit_code != 0,
    )
}

fn observe_cleanup<T>(
    work: impl FnOnce() -> homeboy::core::Result<T>,
    failed: impl FnOnce(&T) -> bool,
) -> homeboy::core::Result<T> {
    let observation = homeboy::core::observation::ActiveObservation::start(
        homeboy::core::observation::NewRunRecordBuilder::new("cleanup").build(),
    )
    .map_err(|error| {
        homeboy::core::log_status!("observe", "phase timing persistence failed: {}", error)
    })
    .ok();
    let _timing = observation
        .as_ref()
        .map(|run| homeboy::core::observation::phase_context::for_run(run.store(), run.run_id()));
    let result = work();
    if let Some(run) = observation {
        run.finish(
            if result.as_ref().is_ok_and(|result| !failed(result)) {
                homeboy::core::observation::RunStatus::Pass
            } else {
                homeboy::core::observation::RunStatus::Fail
            },
            None,
        );
    }
    result
}

/// The order an aggregate sweep visits its categories in.
const CLEANUP_CATEGORY_ORDER: [CleanupCategoryArg; 17] = [
    CleanupCategoryArg::CookBaselines,
    CleanupCategoryArg::RepoArtifacts,
    CleanupCategoryArg::TaskWorktrees,
    CleanupCategoryArg::TerminalRuns,
    CleanupCategoryArg::GateInputs,
    CleanupCategoryArg::PersistedRunArtifacts,
    CleanupCategoryArg::OrphanedArtifactBytes,
    CleanupCategoryArg::RunnerDownloads,
    CleanupCategoryArg::RemoteLabWorkspaces,
    CleanupCategoryArg::RunnerBinaryCaches,
    CleanupCategoryArg::RuntimeTmp,
    CleanupCategoryArg::LeakedTestHomes,
    CleanupCategoryArg::ReleaseArtifacts,
    CleanupCategoryArg::ControllerScratch,
    CleanupCategoryArg::SharedCargoTargets,
    CleanupCategoryArg::CallerCargoTargets,
    CleanupCategoryArg::ExternalStorage,
];

fn cleanup_category_metadata(category: CleanupCategoryArg) -> CleanupInventoryCategoryMetadata {
    match category {
        CleanupCategoryArg::RepoArtifacts => REPO_ARTIFACTS_METADATA,
        CleanupCategoryArg::TaskWorktrees => TASK_WORKTREES_METADATA,
        CleanupCategoryArg::CookBaselines => COOK_BASELINES_METADATA,
        CleanupCategoryArg::TerminalRuns => TERMINAL_RUNS_METADATA,
        CleanupCategoryArg::GateInputs => GATE_INPUTS_METADATA,
        CleanupCategoryArg::PersistedRunArtifacts => PERSISTED_RUN_ARTIFACTS_METADATA,
        CleanupCategoryArg::OrphanedArtifactBytes => ORPHANED_ARTIFACT_BYTES_METADATA,
        CleanupCategoryArg::RunnerDownloads => RUNNER_DOWNLOADS_METADATA,
        CleanupCategoryArg::RemoteLabWorkspaces => REMOTE_LAB_WORKSPACES_METADATA,
        CleanupCategoryArg::RunnerBinaryCaches => RUNNER_BINARY_CACHES_METADATA,
        CleanupCategoryArg::RuntimeTmp => RUNTIME_TMP_METADATA,
        CleanupCategoryArg::LeakedTestHomes => LEAKED_TEST_HOMES_METADATA,
        CleanupCategoryArg::ReleaseArtifacts => RELEASE_ARTIFACTS_METADATA,
        CleanupCategoryArg::ControllerScratch => CONTROLLER_SCRATCH_METADATA,
        CleanupCategoryArg::SharedCargoTargets => SHARED_CARGO_TARGETS_METADATA,
        CleanupCategoryArg::CallerCargoTargets => CALLER_CARGO_TARGETS_METADATA,
        CleanupCategoryArg::ExternalStorage => EXTERNAL_STORAGE_METADATA,
    }
}

/// One pass's wall-clock budget, shared by its phases in the order they start.
///
/// A phase starts only while the remaining budget still covers the minimum it
/// needs to do useful work. Once one phase is deferred every later phase is
/// deferred too, so a pass always runs a prefix of its order and the first
/// deferred phase is exactly where the next pass resumes. A deferred phase was
/// never started: it is reported as `deferred`, never as a 0 ms timeout.
struct CleanupPassBudget {
    deadline: Option<SystemTime>,
    deferred: Option<String>,
}

enum CleanupPhaseAdmission {
    /// Start the phase; it must stop by this deadline.
    Run(Option<SystemTime>),
    /// Do not start the phase this pass, for this reason.
    Deferred(String),
}

impl CleanupPassBudget {
    fn until(deadline: Option<SystemTime>) -> Self {
        Self {
            deadline,
            deferred: None,
        }
    }

    fn admit(&mut self, minimum: Duration) -> CleanupPhaseAdmission {
        if let Some(reason) = &self.deferred {
            return CleanupPhaseAdmission::Deferred(reason.clone());
        }
        let Some(deadline) = self.deadline else {
            return CleanupPhaseAdmission::Run(None);
        };
        let remaining = deadline
            .duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO);
        if remaining >= minimum {
            return CleanupPhaseAdmission::Run(Some(deadline));
        }
        let reason = format!(
            "deferred to the next pass: {} ms of the pass budget remained, below the {} ms a phase needs to start",
            remaining.as_millis(),
            minimum.as_millis()
        );
        self.deferred = Some(reason.clone());
        CleanupPhaseAdmission::Deferred(reason)
    }
}

/// Resolved inputs shared by every category of one aggregate sweep.
struct CleanupSweep {
    args: CleanupArgs,
    selected: CleanupCategorySelection,
    config: defaults::HomeboyConfig,
    policy: CleanupPolicy,
    store: cleanup::StoreAvailability,
}

impl CleanupSweep {
    fn new(args: CleanupArgs) -> homeboy::core::Result<Self> {
        let config = defaults::load_config();
        // One resolver for every category and every specialist command. The
        // aggregate no longer derives its own windows.
        let policy = cleanup::cleanup_policy_from_retention(
            &config.retention,
            CleanupPolicyOverrides {
                terminal_run_days: args.older_than_days,
                runtime_tmp_managed_days: args.runtime_tmp_managed_older_than_days,
                limit: args.limit,
                ..CleanupPolicyOverrides::default()
            },
        )?;
        Ok(Self {
            selected: CleanupCategorySelection::new(args.include.clone(), args.exclude.clone()),
            args,
            config,
            policy,
            // One probe for the whole sweep. Every database-backed category
            // otherwise attempts its own `ObservationStore::open_initialized`,
            // and each attempt is another `create_dir_all` plus WAL
            // journal-file creation against a filesystem that may have no
            // inode left to give — the exact state cleanup is being asked to
            // recover from (#11127, #10603). Probing once turns N failing
            // writes into one, and N generic per-category failures into one
            // named degraded mode.
            store: cleanup::observation_store_availability(),
        })
    }

    fn terminal_run_age_policy(&self) -> TerminalRunAgePolicy {
        TerminalRunAgePolicy::resolve(self.policy.terminal_run_days, self.args.older_than_days)
    }

    fn selected_categories(&self) -> Vec<CleanupCategoryArg> {
        CLEANUP_CATEGORY_ORDER
            .into_iter()
            .filter(|category| self.selected.includes(*category))
            .collect()
    }

    fn finish(
        &self,
        categories: Vec<CleanupInventoryCategory>,
    ) -> homeboy::core::Result<CleanupInventoryResult> {
        let apply = self.args.apply;
        let policy = self.policy;
        let candidate_count = categories
            .iter()
            .map(|category| category.candidate_count)
            .sum();
        let applied_count = categories
            .iter()
            .map(|category| category.applied_count)
            .sum();
        let skipped_count = categories
            .iter()
            .map(|category| category.skipped_count)
            .sum();
        let reconciliation_blocker_count = categories
            .iter()
            .map(|category| category.reconciliation_blocker_count)
            .sum();
        let unsatisfied_native_contract_count = categories
            .iter()
            .map(|category| category.unsatisfied_native_contract_count)
            .sum();
        let estimated_bytes = categories
            .iter()
            .map(|category| category.estimated_bytes)
            .sum();
        let reclaimed_bytes = categories
            .iter()
            .map(|category| category.reclaimed_bytes)
            .sum();
        let measured_inodes = |inodes: fn(&CleanupInventoryCategory) -> Option<u64>| {
            categories
                .iter()
                .filter_map(inodes)
                .reduce(|total, inodes| total + inodes)
        };
        let estimated_inodes = measured_inodes(|category| category.estimated_inodes);
        let reclaimed_inodes = measured_inodes(|category| category.reclaimed_inodes);
        let applied_category_count = applied_category_count(&categories);
        let continuation_category_count = categories
            .iter()
            .filter(|category| is_bounded_continuation(category))
            .count();
        let failed_category_count = categories
            .iter()
            .filter(|category| category.failure.is_some() && !is_bounded_continuation(category))
            .count();
        let actionable = cleanup_actionable(&categories, apply);
        let failure = cleanup_inventory_failure(
            &categories,
            failed_category_count,
            unsatisfied_native_contract_count,
        );
        let output = serde_json::to_value(CleanupInventoryOutput {
            command: "cleanup.inventory",
            status: cleanup_inventory_status(
                failed_category_count,
                unsatisfied_native_contract_count,
                continuation_category_count,
            ),
            mode: if apply { "apply" } else { "dry_run" },
            category_count: categories.len(),
            failed_category_count,
            continuation_category_count,
            continuation_required: continuation_category_count > 0,
            candidate_count,
            applied_count,
            skipped_count,
            reconciliation_blocker_count,
            unsatisfied_native_contract_count,
            applied_category_count,
            failure,
            estimated_bytes,
            reclaimed_bytes,
            estimated_inodes,
            reclaimed_inodes,
            retention: policy,
            categories,
            actionable,
        })
        .map_err(|err| {
            homeboy::core::Error::internal_json(
                err.to_string(),
                Some("cleanup inventory".to_string()),
            )
        })?;
        Ok(CleanupInventoryResult {
            output,
            exit_code: cleanup_inventory_exit_code(
                failed_category_count,
                unsatisfied_native_contract_count,
            ),
        })
    }
}

/// Run one category inside `budget`, or record it as deferred when the budget
/// can no longer start it. Returns whether the category started.
fn run_cleanup_category(
    sweep: &CleanupSweep,
    category: CleanupCategoryArg,
    budget: &mut CleanupPassBudget,
    categories: &mut Vec<CleanupInventoryCategory>,
) -> bool {
    let started = Instant::now();
    let first_category = categories.len();
    let args = &sweep.args;
    let apply = args.apply;
    let metadata = cleanup_category_metadata(category);
    let deadline = match budget.admit(cleanup_category_start_minimum(metadata)) {
        // Each category gets its own bounded turn; a pass deadline can only
        // shorten it.
        CleanupPhaseAdmission::Run(deadline) => {
            cleanup_category_deadline(args.include.len() == 1, deadline)
        }
        CleanupPhaseAdmission::Deferred(reason) => {
            categories.push(cleanup_category_deferred(
                metadata,
                apply,
                reason,
                cleanup_category_replay_command(metadata, args),
            ));
            return false;
        }
    };
    // Copied out for the same reason as `apply`: the per-category closures
    // below borrow `args` for their replay strings, and a `Copy` bool keeps
    // this one out of that borrow entirely.
    let include_untagged = args.include_untagged;
    let config = &sweep.config;
    let policy = sweep.policy;
    let store = &sweep.store;
    let limit = policy.limit;
    match category {
        CleanupCategoryArg::RepoArtifacts => {
            isolate_cleanup_category_bounded(
                categories,
                REPO_ARTIFACTS_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    repo_artifacts_category(
                        apply,
                        cleanup_category_action_deadline(deadline),
                        args.cursor.as_deref(),
                        policy.scan_limit(),
                        args.limit.and_then(|limit| usize::try_from(limit).ok()),
                    )
                    .map(|category| vec![category])
                },
            );
        }

        CleanupCategoryArg::TaskWorktrees => {
            isolate_cleanup_category_bounded(
                categories,
                TASK_WORKTREES_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let category_deadline = cleanup_category_action_deadline(deadline);
                    let remaining = category_deadline
                        .map(|deadline| {
                            deadline.duration_since(SystemTime::now()).map_err(|_| {
                                homeboy::core::Error::internal_unexpected(
                                    "cleanup category deadline exhausted before task-worktree cleanup",
                                )
                            })
                        })
                        .transpose()?;
                    let output = worktree::cleanup_page(worktree::WorktreeCleanupPageOptions {
                        cleanup: WorktreeCleanupOptions {
                            force: false,
                            dry_run: !apply,
                            cleanup_branches: apply,
                            allow_unmerged_branches: false,
                            reaper: None,
                        },
                        limit: args.limit.unwrap_or(500).max(1) as usize,
                        cursor: args.cursor.clone(),
                        deadline: remaining
                            .and_then(|remaining| Instant::now().checked_add(remaining)),
                    })?;
                    task_worktrees_category(output, apply).map(|category| vec![category])
                },
            );
        }

        CleanupCategoryArg::TerminalRuns => {
            isolate_store_backed_cleanup_category_bounded(
                categories,
                TERMINAL_RUNS_METADATA,
                apply,
                args,
                deadline,
                &store,
                || {
                    let output = runs_service::retain_terminal_runs(
                        runs_service::TerminalRunRetentionOptions {
                            apply,
                            age_policy: sweep.terminal_run_age_policy(),
                            limit,
                            cursor: args.cursor.clone(),
                            deadline: cleanup_category_action_deadline(deadline),
                        },
                        |progress| {
                            eprintln!("HOMEBOY_PROGRESS {progress}");
                            report_cleanup_progress(progress);
                        },
                    )?;
                    let continuation = output.continuation_command.clone();
                    let mut category = category_from_output(
                        TERMINAL_RUNS_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.candidate_run_ids.len()
                                + output.file_state.planned_directory_count(),
                            applied_count: output.removed_run_count
                                + output.file_state.removed_directory_count,
                            skipped_count: output.skipped_run_ids.len()
                                + output.file_state.skipped_directory_count,
                            estimated_bytes: output.estimated_bytes,
                            reclaimed_bytes: output.reclaimed_bytes,
                        },
                        output,
                    )?;
                    if let Some(command) = continuation {
                        category.inventory_completeness = "partial".to_string();
                        category.continuation_command = command;
                    }
                    Ok(vec![category])
                },
            );
        }

        CleanupCategoryArg::GateInputs => {
            isolate_cleanup_category_bounded(
                categories,
                GATE_INPUTS_METADATA,
                apply,
                &args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || gate_inputs_category(policy, &args, cleanup_category_action_deadline(deadline)),
            );
        }

        CleanupCategoryArg::PersistedRunArtifacts => {
            isolate_store_backed_cleanup_category_bounded(
                categories,
                PERSISTED_RUN_ARTIFACTS_METADATA,
                apply,
                args,
                deadline,
                &store,
                || persisted_artifacts_category(apply, policy.scan_limit()).map(|row| vec![row]),
            );
        }

        CleanupCategoryArg::OrphanedArtifactBytes => {
            isolate_cleanup_category_bounded(
                categories,
                ORPHANED_ARTIFACT_BYTES_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let output = runs_service::cleanup_orphaned_artifact_bytes(
                        OrphanedArtifactBytesCleanupOptions {
                            apply,
                            // Orphaned artifacts have no cursor. Restricting their source
                            // scan would leave later entries unreachable, so execution
                            // always receives the configured retention limit.
                            limit: policy.scan_limit(),
                        },
                    )?;
                    category_from_output(
                        ORPHANED_ARTIFACT_BYTES_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.planned_count,
                            applied_count: output.removed_count,
                            skipped_count: output.skipped_count,
                            estimated_bytes: output.planned_size_bytes,
                            reclaimed_bytes: output.removed_size_bytes,
                        },
                        output,
                    )
                    .map(|category| vec![category])
                },
            );
        }

        CleanupCategoryArg::RunnerDownloads => {
            isolate_cleanup_category_bounded(
                categories,
                RUNNER_DOWNLOADS_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let output =
                        runs_service::cleanup_runner_downloads(RunnerDownloadCleanupOptions {
                            apply,
                            runner: None,
                            run_id: None,
                            limit: policy.scan_limit(),
                            // Store-tolerant, not store-independent: with the
                            // database shut its liveness veto fails closed and it
                            // retains everything. Passing the probed answer keeps
                            // that verdict without a second failing open.
                            store_available: store.is_available(),
                            // Off unless the operator typed it. This widens the
                            // delete predicate to cover caches written before
                            // intent tagging existed (#11128); the age floor, the
                            // running-run veto, and the never-reap rule for
                            // operator pulls are all untouched by it.
                            include_untagged,
                        })?;
                    // `planned_count`, not `inspected_count`: a candidate is a resource
                    // selected for removal, not every entry the sweep walked past. Using
                    // the inspected total reported `candidate_count: 588, applied_count: 1`
                    // for a sweep that removed everything it selected, which reads as a
                    // 587-resource failure (#9483). The full inspected total remains
                    // visible in this category's nested `output`.
                    category_from_output(
                        RUNNER_DOWNLOADS_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.planned_count,
                            applied_count: output.removed_count,
                            skipped_count: output.skipped_count,
                            estimated_bytes: output.planned_size_bytes,
                            reclaimed_bytes: output.removed_size_bytes,
                        },
                        output,
                    )
                    .map(|category| vec![category])
                },
            );
        }

        CleanupCategoryArg::RemoteLabWorkspaces => {
            isolate_cleanup_category_bounded(
                categories,
                REMOTE_LAB_WORKSPACES_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    remote_lab_workspace_categories(
                        policy,
                        apply,
                        args.cursor.as_deref(),
                        cleanup_category_action_deadline(deadline),
                    )
                },
            );
        }

        CleanupCategoryArg::RunnerBinaryCaches => {
            isolate_cleanup_category_bounded(
                categories,
                RUNNER_BINARY_CACHES_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || runner_binary_cache_categories(policy, apply),
            );
        }

        CleanupCategoryArg::RuntimeTmp => {
            let commands = args
                .runtime_tmp_managed_older_than_days
                .map(|days| runtime_tmp_commands(apply, days));
            let canonical_cleanup_command =
                commands.as_ref().map(|(canonical, _)| canonical.clone());
            let specialist_command = commands.as_ref().map(|(_, specialist)| specialist.clone());
            isolate_cleanup_category_bounded(
                categories,
                RUNTIME_TMP_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides {
                    canonical: canonical_cleanup_command.as_deref(),
                    specialist: specialist_command.as_deref(),
                },
                || {
                    let output = engine::temp::cleanup_runtime_tmp_bounded(
                        engine::temp::RuntimeTempCleanupOptions {
                            apply,
                            older_than_days: policy.runtime_tmp_days,
                            managed_older_than_days: Some(policy.runtime_tmp_managed_days),
                            prefix: None,
                            limit: if apply || args.full {
                                policy.scan_limit()
                            } else {
                                policy.scan_limit().min(OutputBudget::COLLECTION.max_items)
                            },
                            run_max_bytes: policy.runtime_run_max_bytes,
                            run_max_count: policy.runtime_run_max_count,
                            cursor: args.cursor.as_deref(),
                            // Stop at an entry boundary while there is still time to
                            // report, rather than being killed at the category wall
                            // with the cleanup lock still on disk (#14221).
                            deadline: runtime_tmp_scan_deadline(deadline),
                        },
                    )?;
                    let has_more = output.has_more;
                    let next_cursor = output.next_cursor.clone();
                    let mut category = category_from_output(
                        RUNTIME_TMP_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.planned_count,
                            applied_count: output.removed_count,
                            skipped_count: output.skipped_count,
                            estimated_bytes: output.totals.planned_size_bytes,
                            reclaimed_bytes: output.totals.removed_size_bytes,
                        },
                        output,
                    )?;
                    if let Some((canonical, specialist)) = commands {
                        (
                            category.canonical_cleanup_command,
                            category.specialist_command,
                        ) = (canonical, specialist);
                    }
                    // A pass that stopped with inventory left is not a complete
                    // inventory. Reporting `complete` here made a 290 GB backlog
                    // read as a clean zero-candidate sweep.
                    if has_more {
                        category.inventory_completeness = "partial".to_string();
                        if let Some(cursor) = next_cursor {
                            category.continuation_command = format!(
                                "{} --cursor {}",
                                category.canonical_cleanup_command,
                                posix_quote_arg(&cursor)
                            );
                        }
                    }
                    Ok(vec![category])
                },
            );
        }

        // Sits beside `runtime-tmp` because operators reach for them together and
        // apart because they prove ownership differently: `runtime-tmp` reads pin
        // files under the Homeboy runtime root, this reads a filename marker under
        // the roots `tempfile` actually resolves. When `TMPDIR` and the runtime root
        // differ — and on any host that moved `TMPDIR` to a dedicated volume they do
        // — the second category is the only one looking at the leak (#11073).
        CleanupCategoryArg::LeakedTestHomes => {
            isolate_cleanup_category_bounded(
                categories,
                LEAKED_TEST_HOMES_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let output = cleanup::cleanup_leaked_test_homes(
                        cleanup::LeakedTestHomeCleanupOptions {
                            apply,
                            min_age: policy.leaked_test_home_min_age(),
                            max_total_bytes: policy.leaked_test_home_max_total_bytes,
                            limit: policy.scan_limit(),
                            roots: Vec::new(),
                        },
                    )?;
                    category_from_output(
                        LEAKED_TEST_HOMES_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.planned_count,
                            applied_count: output.removed_count,
                            skipped_count: output.skipped_count,
                            estimated_bytes: output.planned_size_bytes,
                            reclaimed_bytes: output.removed_size_bytes,
                        },
                        output,
                    )
                    .map(|category| vec![category])
                },
            );
        }

        // Not reachable by `orphaned-artifact-bytes`, which shares the artifact
        // root: these directories are referenced by durable release records, so
        // that category correctly inventories zero candidates against them. They
        // are live, not orphaned, and bounding them needs a policy of its own
        // (#14223).
        CleanupCategoryArg::ReleaseArtifacts => {
            isolate_cleanup_category_bounded(
                categories,
                RELEASE_ARTIFACTS_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let output = cleanup::cleanup_release_artifacts(
                        cleanup::ReleaseArtifactCleanupOptions {
                            apply,
                            max_count_per_repo: policy.release_artifact_max_count,
                            max_bytes_per_repo: policy.release_artifact_max_bytes,
                            min_age: policy.release_artifact_min_age(),
                            limit: policy.scan_limit(),
                            root: None,
                        },
                    )?;
                    // `candidate_count` and `estimated_bytes` come straight from
                    // the category, which derives both from the same retention
                    // decision that gates removal. Recomputing them here would be a
                    // second place for the plan and the apply to disagree (#14222).
                    category_from_output(
                        RELEASE_ARTIFACTS_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.candidate_count,
                            applied_count: output.removed_count,
                            skipped_count: output.skipped_count,
                            estimated_bytes: output.estimated_bytes,
                            reclaimed_bytes: output.reclaimed_bytes,
                        },
                        output,
                    )
                    .map(|category| vec![category])
                },
            );
        }

        CleanupCategoryArg::ControllerScratch => {
            isolate_cleanup_category_bounded(
                categories,
                CONTROLLER_SCRATCH_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let output = homeboy::agents::controller_scratch::cleanup(
                        homeboy::agents::controller_scratch::ControllerScratchCleanupOptions {
                            apply,
                            limit: policy.scan_limit(),
                            full: args.full,
                            // Only an explicit override replaces the scratch-specific
                            // age policy. It does not change recovery artifact retention.
                            retention_override_seconds: args
                                .older_than_days
                                .map(|days| days.saturating_mul(86_400)),
                        },
                        args.cursor.as_deref(),
                        if storage_maintenance::categories_run_in_process() {
                            // There is no category supervisor to reserve reporting time for.
                            deadline.map(|end| {
                                Instant::now()
                                    + end.duration_since(SystemTime::now()).unwrap_or_default()
                            })
                        } else {
                            runtime_tmp_scan_deadline(deadline)
                        },
                    )?;
                    // Trees inside retained workspaces are not candidates of their
                    // own here, but the capacity they free is part of the total.
                    let trees = &output.dependency_trees;
                    let trees_complete = trees.complete;
                    let estimated_inodes = output.estimated_inodes + trees.estimated_inodes;
                    let reclaimed_inodes = output.reclaimed_inodes + trees.reclaimed_inodes;
                    category_from_output(
                        CONTROLLER_SCRATCH_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.candidate_count,
                            applied_count: output.applied_count,
                            skipped_count: output.skipped_count,
                            estimated_bytes: output.estimated_bytes + trees.estimated_bytes,
                            reclaimed_bytes: output.reclaimed_bytes + trees.reclaimed_bytes,
                        },
                        output,
                    )
                    .map(|mut category| {
                        category.estimated_inodes = Some(estimated_inodes);
                        category.reclaimed_inodes = Some(reclaimed_inodes);
                        if !trees_complete {
                            category.inventory_completeness = "partial".to_string();
                        }
                        if let Some(next) =
                            category.output.get("next_command").and_then(Value::as_str)
                        {
                            category.inventory_completeness = "partial".to_string();
                            category.continuation_command = next.to_string();
                        }
                        vec![category]
                    })
                },
            );
        }
        CleanupCategoryArg::SharedCargoTargets => {
            isolate_cleanup_category_bounded(
                categories,
                SHARED_CARGO_TARGETS_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let output = cleanup::cleanup_shared_cargo_targets(
                        cleanup::CargoTargetCleanupOptions {
                            root: None,
                            apply,
                            older_than: policy.shared_store_min_age(),
                            max_bytes: policy.shared_store_max_bytes,
                            limit: policy.scan_limit(),
                            cursor: args.cursor.clone(),
                            now: std::time::SystemTime::now(),
                            lease_ttl: policy.shared_store_lease_ttl(),
                            deadline: cleanup_category_action_deadline(deadline),
                        },
                    )?;
                    category_from_output(
                        SHARED_CARGO_TARGETS_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.candidate_count,
                            applied_count: output.applied_count,
                            skipped_count: output.skipped_count,
                            estimated_bytes: output
                                .candidates
                                .iter()
                                .map(|store| store.size_bytes)
                                .sum(),
                            reclaimed_bytes: output.reclaimed_bytes,
                        },
                        output,
                    )
                    .map(|category| vec![category])
                },
            );
        }

        CleanupCategoryArg::CookBaselines => {
            isolate_cleanup_category_bounded(
                categories,
                COOK_BASELINES_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    cook_baselines::category(
                        apply,
                        policy.scan_limit(),
                        args.cursor.as_deref(),
                        cleanup_category_action_deadline(deadline),
                    )
                    .map(|row| vec![row])
                },
            );
        }

        CleanupCategoryArg::CallerCargoTargets => {
            isolate_cleanup_category_bounded(
                categories,
                CALLER_CARGO_TARGETS_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let output = cleanup::cleanup_caller_cargo_targets(
                        cleanup::CallerCargoTargetCleanupOptions {
                            roots: cleanup::caller_cargo_target_roots(),
                            apply,
                            min_idle: policy.caller_cargo_target_min_idle(),
                            limit: policy.scan_limit(),
                            cursor: args.cursor.clone(),
                            now: SystemTime::now(),
                            deadline: cleanup_category_action_deadline(deadline),
                        },
                    )?;
                    category_from_output(
                        CALLER_CARGO_TARGETS_METADATA,
                        apply,
                        CleanupCategoryMetrics {
                            candidate_count: output.candidate_count,
                            applied_count: output.applied_count,
                            skipped_count: output.skipped_count,
                            estimated_bytes: output.estimated_bytes,
                            reclaimed_bytes: output.reclaimed_bytes,
                        },
                        output,
                    )
                    .map(|mut category| {
                        if let Some(next) =
                            category.output.get("next_command").and_then(Value::as_str)
                        {
                            category.inventory_completeness = "partial".to_string();
                            category.continuation_command = next.to_string();
                        }
                        vec![category]
                    })
                },
            );
        }

        CleanupCategoryArg::ExternalStorage => {
            isolate_cleanup_category_bounded(
                categories,
                EXTERNAL_STORAGE_METADATA,
                apply,
                args,
                deadline,
                CleanupCategoryCommandOverrides::default(),
                || {
                    let output = cleanup::cleanup_external_storage_from_extensions(
                        cleanup::ExternalStorageCleanupOptions {
                            apply,
                            min_age_days: config.retention.external_storage_days,
                            max_bytes: config.retention.external_storage_max_bytes,
                            reserve_bytes: config.retention.external_storage_reserve_bytes,
                            limit: policy.scan_limit(),
                            evidence_limit: if args.full {
                                policy.scan_limit()
                            } else {
                                OutputBudget::COLLECTION.max_items
                            },
                            deadline: cleanup_category_action_deadline(deadline),
                        },
                    )?;
                    external_storage_category(output, apply)
                },
            );
        }
    }
    // An isolated child has already projected its detail before returning.
    if !args.full && cleanup_category_runs_in_process(metadata) {
        let export = cleanup_replay_command(args, true, true);
        let budget = cleanup_detail_budget(args.limit);
        for category in &mut categories[first_category..] {
            bound_category_evidence(
                &mut category.output,
                budget,
                &category.continuation_command,
                &export,
            );
        }
    }
    homeboy_engine_primitives::phase_timing::PhaseTimer::current().finish(
        &format!("cleanup.{}", metadata.category),
        started,
        categories[first_category..]
            .iter()
            .any(|category| category.failure.is_some()),
    );
    true
}

/// Aggregate status for one `cleanup.inventory` pass.
///
/// A failed category or an unsatisfied native contract both mean the pass
/// cannot be taken at face value, so both elevate the run out of `succeeded`.
/// They are counted separately: a failed category means execution itself did
/// not complete, while an unsatisfied contract means execution completed but
/// a provider-declared capability could not run, which is a different repair
/// (#14955). A bounded continuation alone -- no failures, no unsatisfied
/// contracts -- stays `partial`, not a failure (#12727).
/// Name the failure behind a nonzero inventory exit: the first failed
/// category and its cause, or the unexecuted native contracts.
fn cleanup_inventory_failure(
    categories: &[CleanupInventoryCategory],
    failed_category_count: usize,
    unsatisfied_native_contract_count: usize,
) -> Option<CleanupInventoryCategoryFailure> {
    if let Some((category, failure)) = categories.iter().find_map(|category| {
        category
            .failure
            .as_ref()
            .filter(|_| !is_bounded_continuation(category))
            .map(|failure| (category, failure))
    }) {
        return Some(CleanupInventoryCategoryFailure {
            code: failure.code.clone(),
            message: format!(
                "{failed_category_count} cleanup categor{} failed; first: {}: {}",
                if failed_category_count == 1 {
                    "y"
                } else {
                    "ies"
                },
                category.category,
                failure.message
            ),
            retryable: failure.retryable,
        });
    }
    (unsatisfied_native_contract_count > 0).then(|| CleanupInventoryCategoryFailure {
        code: "cleanup.native_contract_unsatisfied".to_string(),
        message: format!(
            "{unsatisfied_native_contract_count} provider-declared native cleanup contract(s) could not be executed"
        ),
        retryable: None,
    })
}

fn cleanup_inventory_status(
    failed_category_count: usize,
    unsatisfied_native_contract_count: usize,
    continuation_category_count: usize,
) -> &'static str {
    if failed_category_count > 0 || unsatisfied_native_contract_count > 0 {
        "partial_failure"
    } else if continuation_category_count > 0 {
        "partial"
    } else {
        "succeeded"
    }
}

/// Process exit code for one `cleanup.inventory` pass.
///
/// Nonzero for the same two conditions that elevate `status` to
/// `partial_failure`, so a scheduled `homeboy cleanup --apply` reports
/// `needs_attention` through the existing schedule-notification exit-code
/// path instead of silently looking like a healthy, unchanged run (#14955).
fn cleanup_inventory_exit_code(
    failed_category_count: usize,
    unsatisfied_native_contract_count: usize,
) -> i32 {
    if failed_category_count == 0 && unsatisfied_native_contract_count == 0 {
        0
    } else {
        1
    }
}

fn cleanup_replay_command(args: &CleanupArgs, full: bool, include_cursor: bool) -> String {
    let mut command = "homeboy cleanup".to_string();
    if !args.include.is_empty() {
        command.push_str(&format!(
            " --include {}",
            args.include
                .iter()
                .map(cleanup_category_arg_name)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if !args.exclude.is_empty() {
        command.push_str(&format!(
            " --exclude {}",
            args.exclude
                .iter()
                .map(cleanup_category_arg_name)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if args.include_untagged {
        command.push_str(" --include-untagged");
    }
    if args.apply {
        command.push_str(" --apply");
    }
    if let Some(days) = args.older_than_days {
        command.push_str(&format!(" --older-than-days {days}"));
    }
    if let Some(days) = args.runtime_tmp_managed_older_than_days {
        command.push_str(&format!(" --runtime-tmp-managed-older-than-days {days}"));
    }
    if let Some(limit) = args.limit {
        command.push_str(&format!(" --limit {limit}"));
    }
    if include_cursor {
        if let Some(cursor) = &args.cursor {
            command.push_str(&format!(" --cursor {}", posix_quote_arg(cursor)));
        }
    }
    if full {
        command.push_str(" --full");
    }
    command
}

fn cleanup_category_arg_name(category: &CleanupCategoryArg) -> &'static str {
    match category {
        CleanupCategoryArg::RepoArtifacts => "repo-artifacts",
        CleanupCategoryArg::TaskWorktrees => "task-worktrees",
        CleanupCategoryArg::CookBaselines => "cook-baselines",
        CleanupCategoryArg::TerminalRuns => "terminal-runs",
        CleanupCategoryArg::GateInputs => "gate-inputs",
        CleanupCategoryArg::PersistedRunArtifacts => "persisted-run-artifacts",
        CleanupCategoryArg::OrphanedArtifactBytes => "orphaned-artifact-bytes",
        CleanupCategoryArg::RunnerDownloads => "runner-downloads",
        CleanupCategoryArg::RunnerBinaryCaches => "runner-binary-caches",
        CleanupCategoryArg::RemoteLabWorkspaces => "remote-lab-workspaces",
        CleanupCategoryArg::RuntimeTmp => "runtime-tmp",
        CleanupCategoryArg::ControllerScratch => "controller-scratch",
        CleanupCategoryArg::SharedCargoTargets => "shared-cargo-targets",
        CleanupCategoryArg::CallerCargoTargets => "caller-cargo-targets",
        CleanupCategoryArg::LeakedTestHomes => "leaked-test-homes",
        CleanupCategoryArg::ReleaseArtifacts => "release-artifacts",
        CleanupCategoryArg::ExternalStorage => "external-storage",
    }
}

fn isolate_cleanup_category(
    categories: &mut Vec<CleanupInventoryCategory>,
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    commands: CleanupCategoryCommandOverrides<'_>,
    replay: impl FnOnce() -> String,
    action: impl FnOnce() -> homeboy::core::Result<Vec<CleanupInventoryCategory>>,
) {
    match action() {
        Ok(mut completed) => categories.append(&mut completed),
        Err(error) => categories.push(cleanup_category_error(
            metadata, apply, commands, replay, error,
        )),
    }
}

fn cleanup_category_error(
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    commands: CleanupCategoryCommandOverrides<'_>,
    replay: impl FnOnce() -> String,
    error: homeboy::core::Error,
) -> CleanupInventoryCategory {
    if error.code == homeboy::core::error::ErrorCode::CleanupCategoryLocked {
        let mut category = cleanup_category_deferred(metadata, apply, error.message, replay());
        if !error.details.is_null() {
            category.output["details"] = error.details;
        }
        category
    } else {
        cleanup_category_failure(
            metadata,
            apply,
            commands.canonical,
            commands.specialist,
            error,
        )
    }
}

#[derive(Clone, Copy, Default)]
struct CleanupCategoryCommandOverrides<'a> {
    canonical: Option<&'a str>,
    specialist: Option<&'a str>,
}

fn isolate_cleanup_category_bounded(
    categories: &mut Vec<CleanupInventoryCategory>,
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    args: &CleanupArgs,
    deadline: Option<SystemTime>,
    commands: CleanupCategoryCommandOverrides<'_>,
    action: impl FnOnce() -> homeboy::core::Result<Vec<CleanupInventoryCategory>>,
) {
    // Admission against the pass budget already happened in
    // `run_cleanup_category`, before dispatch: a category that reaches here
    // has at least `cleanup_category_start_minimum` to work with.
    if cleanup_category_runs_in_process(metadata) {
        if is_cleanup_category_child(metadata) {
            eprintln!(
                "HOMEBOY_PROGRESS {{\"phase\":\"cleanup_category\",\"current\":\"{}\"}}",
                metadata.category
            );
        }
        // A spawned child is reaped by its supervisor; only a category with
        // no supervisor stops its fixture at its own deadline.
        let fixture_deadline = deadline.filter(|_| !is_cleanup_category_child(metadata));
        let fixture = run_cleanup_category_fixture(metadata.category, fixture_deadline);
        if let Ok(Some(timeout)) = fixture {
            categories.push(cleanup_category_timeout_failure(
                metadata,
                apply,
                timeout,
                Some(format!("fixture: {}", metadata.category)),
                cleanup_category_replay_command(metadata, args),
            ));
            return;
        }
        isolate_cleanup_category(
            categories,
            metadata,
            apply,
            commands,
            || cleanup_category_replay_command(metadata, args),
            || {
                fixture?;
                action()
            },
        );
        return;
    }

    if metadata.category == TERMINAL_RUNS_METADATA.category {
        eprintln!("[cleanup category=terminal_runs phase=starting]");
    }
    report_cleanup_progress(serde_json::json!({
        "phase": "category_running",
        "category": metadata.category,
        "continuation_command": metadata.canonical_cleanup_command(apply),
    }));
    match run_cleanup_category_process(metadata, args, deadline) {
        Ok(mut completed) => {
            let failed = completed.iter().any(|category| category.failure.is_some());
            let deferred = completed
                .iter()
                .any(|row| row.outcome == CLEANUP_PHASE_OUTCOME_DEFERRED);
            report_cleanup_progress(serde_json::json!({
                "phase": if failed { "category_failed" } else if deferred { "category_deferred" } else { "category_completed" },
                "category": metadata.category,
                "outcome": if failed { "failed" } else if deferred { CLEANUP_PHASE_OUTCOME_DEFERRED } else if completed.iter().any(is_bounded_continuation) { "partial" } else { "completed" },
                "continuation_command": completed.iter().find(|category| is_bounded_continuation(category))
                    .map(|category| category.continuation_command.clone())
                    .unwrap_or_else(|| metadata.canonical_cleanup_command(apply)),
            }));
            categories.append(&mut completed)
        }
        Err(category) => {
            let category = *category;
            report_cleanup_progress(serde_json::json!({
                "phase": "category_failed",
                "category": metadata.category,
                "outcome": category.outcome.clone(),
                "last_progress": category.last_progress.clone(),
                "continuation_command": category.continuation_command.clone(),
            }));
            categories.push(category)
        }
    }
}

fn run_cleanup_category_process(
    metadata: CleanupInventoryCategoryMetadata,
    args: &CleanupArgs,
    deadline: Option<SystemTime>,
) -> std::result::Result<Vec<CleanupInventoryCategory>, Box<CleanupInventoryCategory>> {
    let wall_clock_budget =
        cleanup_category_timeout(cleanup_category_budget(args.include.len() == 1), deadline);
    if wall_clock_budget <= CLEANUP_CHILD_TERMINATION_ALLOWANCE.saturating_mul(2) {
        return Err(Box::new(cleanup_category_timeout_failure(
            metadata,
            args.apply,
            Duration::ZERO,
            Some(
                "aggregate cleanup has too little time remaining to start and reap this category"
                    .to_string(),
            ),
            cleanup_category_replay_command(metadata, args),
        )));
    }
    let timeout = wall_clock_budget.saturating_sub(CLEANUP_CHILD_TERMINATION_ALLOWANCE);
    let mut process = match std::env::current_exe() {
        Ok(executable) => Command::new(executable),
        Err(error) => {
            return Err(Box::new(cleanup_category_process_failure(
                metadata,
                args.apply,
                timeout,
                None,
                format!("resolve cleanup category executable: {error}"),
            )))
        }
    };
    process
        .args([
            "--placement",
            "local",
            "cleanup",
            "--include",
            metadata.include_arg,
        ])
        .env(CLEANUP_CATEGORY_CHILD_ENV, metadata.category)
        .env(
            CLEANUP_CATEGORY_CHILD_TIMEOUT_ENV,
            timeout
                .saturating_sub(CLEANUP_CHILD_TERMINATION_ALLOWANCE)
                .as_millis()
                .to_string(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    append_cleanup_child_args(&mut process, args);
    let evidence = spool_full_cleanup_evidence(&mut process, args.full).map_err(|error| {
        Box::new(cleanup_category_process_failure(
            metadata,
            args.apply,
            timeout,
            None,
            format!("spool cleanup category evidence: {error}"),
        ))
    })?;
    homeboy::core::engine::command::isolate_process_tree(&mut process);
    let mut last_progress = None;
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(Box::new(cleanup_category_process_failure(
                metadata,
                args.apply,
                timeout,
                None,
                format!("start cleanup category process: {error}"),
            )))
        }
    };
    let supervised = match homeboy::core::engine::command::wait_with_bounded_output_supervised(
        &mut child,
        CLEANUP_CATEGORY_OUTPUT_LIMIT,
        timeout,
        if metadata.category == TERMINAL_RUNS_METADATA.category {
            cleanup_category_heartbeat().min(Duration::from_secs(1))
        } else {
            cleanup_category_heartbeat()
        },
        || false,
        |elapsed, tail| {
            let progress = tail
                .lines()
                .rev()
                .find(|line| line.starts_with("HOMEBOY_PROGRESS "))
                .or_else(|| tail.lines().last())
                .map(str::trim)
                .filter(|line| !line.is_empty());
            if let Some(progress) = progress {
                last_progress = Some(progress.to_string());
                if metadata.category == TERMINAL_RUNS_METADATA.category {
                    if let Some(mut event) = terminal_retention_progress(progress) {
                        event["category"] = serde_json::json!(metadata.category);
                        report_cleanup_progress(event);
                    }
                }
            }
            eprintln!(
                "[cleanup category={} phase=running remaining_ms={}] {}",
                metadata.category,
                timeout.saturating_sub(elapsed).as_millis(),
                progress.unwrap_or("waiting for category evidence")
            );
            Ok(())
        },
    ) {
        Ok(output) => output,
        Err(error) => {
            return Err(Box::new(cleanup_category_process_failure(
                metadata,
                args.apply,
                timeout,
                last_progress,
                format!("supervise cleanup category process: {error}"),
            )))
        }
    };
    if supervised.termination
        != homeboy::core::engine::command::SupervisedCommandTermination::Completed
    {
        let continuation = last_progress
            .as_deref()
            .filter(|_| metadata.category == TERMINAL_RUNS_METADATA.category)
            .and_then(terminal_retention_progress)
            .and_then(|progress| progress["resume_command"].as_str().map(str::to_owned))
            .unwrap_or_else(|| cleanup_category_replay_command(metadata, args));
        return Err(Box::new(cleanup_category_timeout_failure(
            metadata,
            args.apply,
            timeout,
            last_progress,
            continuation,
        )));
    }

    let stdout_capture = &supervised.output.capture.stdout;
    if stdout_capture.truncated {
        return Err(Box::new(cleanup_category_process_failure(
            metadata,
            args.apply,
            timeout,
            last_progress,
            format!(
                "cleanup category evidence exceeded the {} byte limit ({} bytes)",
                stdout_capture.byte_limit, stdout_capture.bytes_seen
            ),
        )));
    }
    let envelope = match parse_cleanup_child_evidence(evidence, &supervised.output.stdout) {
        Ok(value) => value,
        Err(error) => {
            return Err(Box::new(cleanup_category_process_failure(
                metadata,
                args.apply,
                timeout,
                last_progress,
                format!("parse cleanup category evidence: {error}"),
            )))
        }
    };
    let Some(rows) = envelope
        .pointer("/data/categories")
        .and_then(Value::as_array)
    else {
        return Err(Box::new(cleanup_category_process_failure(
            metadata,
            args.apply,
            timeout,
            last_progress,
            format!(
                "cleanup category process returned no category evidence (status {:?})",
                supervised.output.status.code()
            ),
        )));
    };
    let mut categories = Vec::with_capacity(rows.len());
    for row in rows {
        let mut category: CleanupInventoryCategory = match serde_json::from_value(row.clone()) {
            Ok(category) => category,
            Err(error) => {
                return Err(Box::new(cleanup_category_process_failure(
                    metadata,
                    args.apply,
                    timeout,
                    last_progress,
                    format!("decode cleanup category evidence: {error}"),
                )))
            }
        };
        category.timeout_ms = timeout.as_millis();
        if category.last_progress.is_none() {
            category.last_progress.clone_from(&last_progress);
        }
        category.cleanup_run_ref = active_cleanup_run_ref();
        categories.push(category);
    }
    Ok(categories)
}

fn terminal_retention_progress(line: &str) -> Option<Value> {
    serde_json::from_str::<Value>(line.strip_prefix("HOMEBOY_PROGRESS ")?)
        .ok()
        .filter(Value::is_object)
}

// Explicit evidence exports can exceed the supervisor's bounded pipe capture.
// Keep deadline supervision and stderr progress, but spool stdout privately.
fn spool_full_cleanup_evidence(
    process: &mut Command,
    full: bool,
) -> std::io::Result<Option<std::fs::File>> {
    if !full {
        return Ok(None);
    }
    let evidence = tempfile::tempfile()?;
    process.stdout(Stdio::from(evidence.try_clone()?));
    Ok(Some(evidence))
}

fn parse_cleanup_child_evidence(
    evidence: Option<std::fs::File>,
    stdout: &[u8],
) -> serde_json::Result<Value> {
    if let Some(mut evidence) = evidence {
        std::io::Seek::rewind(&mut evidence).map_err(serde_json::Error::io)?;
        serde_json::from_reader(std::io::BufReader::new(evidence))
    } else {
        serde_json::from_slice(stdout)
    }
}

fn append_cleanup_child_args(process: &mut Command, args: &CleanupArgs) {
    if args.apply {
        process.arg("--apply");
    }
    if args.include_untagged {
        process.arg("--include-untagged");
    }
    if let Some(days) = args.older_than_days {
        process.args(["--older-than-days", &days.to_string()]);
    }
    if let Some(days) = args.runtime_tmp_managed_older_than_days {
        process.args(["--runtime-tmp-managed-older-than-days", &days.to_string()]);
    }
    if let Some(limit) = args.limit {
        process.args(["--limit", &limit.to_string()]);
    }
    if args.full {
        process.arg("--full");
    }
    if let Some(cursor) = &args.cursor {
        process.args(["--cursor", cursor]);
    }
}

/// Smallest budget worth starting an in-process phase with.
///
/// Below this the phase cannot do useful work and would only report a
/// timeout it was never given a chance to avoid.
const CLEANUP_CATEGORY_MINIMUM_BUDGET: Duration = Duration::from_millis(250);

/// Smallest budget worth spawning a category process with: enough to start
/// it, let it work, and still reap it inside its termination allowance.
const CLEANUP_SPAWNED_CATEGORY_MINIMUM_BUDGET: Duration = CLEANUP_CHILD_TERMINATION_ALLOWANCE
    .saturating_mul(2)
    .saturating_add(Duration::from_secs(1));

/// Whether this process is the isolated child running `metadata`'s category.
fn is_cleanup_category_child(metadata: CleanupInventoryCategoryMetadata) -> bool {
    std::env::var(CLEANUP_CATEGORY_CHILD_ENV).ok().as_deref() == Some(metadata.category)
}

/// Whether `metadata`'s category runs in this process rather than in an
/// isolated, supervised child.
fn cleanup_category_runs_in_process(metadata: CleanupInventoryCategoryMetadata) -> bool {
    cfg!(test)
        || is_cleanup_category_child(metadata)
        || storage_maintenance::categories_run_in_process()
}

/// The least pass budget a category must have left to be started at all.
fn cleanup_category_start_minimum(metadata: CleanupInventoryCategoryMetadata) -> Duration {
    if cleanup_category_runs_in_process(metadata) {
        CLEANUP_CATEGORY_MINIMUM_BUDGET
    } else {
        CLEANUP_SPAWNED_CATEGORY_MINIMUM_BUDGET
    }
}

/// Outcome marker for a phase that could not start work this pass.
const CLEANUP_PHASE_OUTCOME_DEFERRED: &str = "deferred";

/// A resumable category that did not start work, not a failure or timeout.
fn cleanup_category_deferred(
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    reason: String,
    continuation_command: String,
) -> CleanupInventoryCategory {
    CleanupInventoryCategory {
        category: metadata.category.to_string(),
        canonical_cleanup_command: continuation_command.clone(),
        specialist_command: metadata.specialist_command(apply).to_string(),
        included: true,
        skipped: true,
        skip_reason: Some(reason.clone()),
        failure: None,
        outcome: CLEANUP_PHASE_OUTCOME_DEFERRED.to_string(),
        inventory_completeness: "partial".to_string(),
        timeout_ms: 0,
        last_progress: None,
        continuation_command: continuation_command.clone(),
        cleanup_run_ref: active_cleanup_run_ref(),
        candidate_count: 0,
        applied_count: 0,
        skipped_count: 0,
        reconciliation_blocker_count: 0,
        reconciliation_command: None,
        unsatisfied_native_contract_count: 0,
        estimated_bytes: 0,
        reclaimed_bytes: 0,
        estimated_inodes: None,
        reclaimed_inodes: None,
        output: serde_json::json!({
            "category": metadata.category,
            "outcome": CLEANUP_PHASE_OUTCOME_DEFERRED,
            "reason": reason,
            "continuation_command": continuation_command,
        }),
    }
}

/// Budget a cleanup category according to how the operator can resume it.
///
/// Multi-category sweeps retain the shorter isolation budget so one hung owner
/// cannot starve everything after it. A scoped category is itself the published
/// continuation, so it receives the aggregate budget and can finish legitimate
/// work whose cost scales with retained resources (#12727).
fn cleanup_category_budget(scoped: bool) -> Duration {
    test_cleanup_category_timeout().unwrap_or_else(|| {
        let retention = defaults::load_config().retention;
        let seconds = if scoped {
            retention
                .cleanup_category_max_seconds
                .max(retention.cleanup_aggregate_max_seconds)
        } else {
            retention.cleanup_category_max_seconds
        };
        Duration::from_secs(seconds)
    })
}

/// The deadline one category's turn must stop by: its own budget from now,
/// shortened by the pass deadline when one exists.
fn cleanup_category_deadline(
    scoped: bool,
    pass_deadline: Option<SystemTime>,
) -> Option<SystemTime> {
    SystemTime::now().checked_add(cleanup_category_timeout(
        cleanup_category_budget(scoped),
        pass_deadline,
    ))
}

fn cleanup_category_timeout(required: Duration, deadline: Option<SystemTime>) -> Duration {
    deadline.map_or(required, |deadline| {
        required.min(
            deadline
                .duration_since(SystemTime::now())
                .unwrap_or(Duration::ZERO),
        )
    })
}

/// Bound direct category work to the child process's inherited allowance, not
/// merely the parent aggregate wall. Reserve time for the child to serialize
/// evidence before its supervisor reaps it.
fn cleanup_category_action_deadline(deadline: Option<SystemTime>) -> Option<SystemTime> {
    let child_deadline = std::env::var(CLEANUP_CATEGORY_CHILD_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|milliseconds| {
            SystemTime::now().checked_add(
                Duration::from_millis(milliseconds)
                    .saturating_sub(CLEANUP_CHILD_TERMINATION_ALLOWANCE),
            )
        });
    match (deadline, child_deadline) {
        (Some(parent), Some(child)) => Some(parent.min(child)),
        (Some(parent), None) => Some(parent),
        (None, Some(child)) => Some(child),
        (None, None) => None,
    }
}

fn cleanup_category_heartbeat() -> Duration {
    if cfg!(any(test, feature = "test-support")) {
        Duration::from_millis(50)
    } else {
        CLEANUP_CATEGORY_HEARTBEAT
    }
}

#[cfg(any(test, feature = "test-support"))]
fn test_cleanup_category_timeout() -> Option<Duration> {
    std::env::var(CLEANUP_CATEGORY_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
}

#[cfg(not(any(test, feature = "test-support")))]
fn test_cleanup_category_timeout() -> Option<Duration> {
    None
}

/// Run the test fixture standing in for `category`'s work. Returns how long it
/// ran when it outlived `deadline` and was stopped there.
#[cfg(any(test, feature = "test-support"))]
fn run_cleanup_category_fixture(
    category: &str,
    deadline: Option<SystemTime>,
) -> homeboy::core::Result<Option<Duration>> {
    let Some(fixture) = std::env::var_os(CLEANUP_CATEGORY_FIXTURE_ENV) else {
        return Ok(None);
    };
    eprintln!("HOMEBOY_PROGRESS {{\"phase\":\"fixture\",\"current\":\"{category}\"}}");
    let io_error = |error: std::io::Error| {
        homeboy::core::Error::internal_io(
            error.to_string(),
            Some(format!("run {category} cleanup test fixture")),
        )
    };
    let started = Instant::now();
    let mut child = Command::new(fixture)
        .arg(category)
        .spawn()
        .map_err(io_error)?;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(io_error)? {
            break status;
        }
        if deadline.is_some_and(|deadline| SystemTime::now() >= deadline) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Some(started.elapsed()));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if status.success() {
        Ok(None)
    } else {
        Err(homeboy::core::Error::internal_unexpected(format!(
            "{category} cleanup test fixture exited with {status}"
        )))
    }
}

#[cfg(not(any(test, feature = "test-support")))]
fn run_cleanup_category_fixture(
    _category: &str,
    _deadline: Option<SystemTime>,
) -> homeboy::core::Result<Option<Duration>> {
    Ok(None)
}

/// Whether a category stopped because it ran out of bounded time rather than
/// because it broke.
///
/// A category that exhausts its budget has done nothing wrong: it published a
/// `continuation_command` and can be resumed. Treating that as a failure is
/// what let one slow category poison the exit status of a sweep that had
/// already reclaimed bytes, driving `consecutive_failures` up until the
/// scheduler disabled automatic retention entirely (#12727).
fn is_bounded_continuation(category: &CleanupInventoryCategory) -> bool {
    category.outcome == CLEANUP_CATEGORY_OUTCOME_TIMED_OUT
        || category.outcome == CLEANUP_PHASE_OUTCOME_DEFERRED
        || (category.failure.is_none() && category.inventory_completeness == "partial")
}

/// Outcome marker for a category that exhausted its bounded time budget.
const CLEANUP_CATEGORY_OUTCOME_TIMED_OUT: &str = "timed_out";

fn cleanup_category_timeout_failure(
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    timeout: Duration,
    last_progress: Option<String>,
    continuation_command: String,
) -> CleanupInventoryCategory {
    CleanupInventoryCategory {
        category: metadata.category.to_string(),
        canonical_cleanup_command: continuation_command.clone(),
        specialist_command: metadata.specialist_command(apply).to_string(),
        included: true,
        skipped: true,
        skip_reason: Some(format!(
            "cleanup category exceeded its {} ms deadline",
            timeout.as_millis()
        )),
        failure: Some(CleanupInventoryCategoryFailure {
            code: "cleanup.category_timeout".to_string(),
            message: format!(
                "cleanup category `{}` exceeded its deadline",
                metadata.category
            ),
            retryable: Some(true),
        }),
        outcome: CLEANUP_CATEGORY_OUTCOME_TIMED_OUT.to_string(),
        inventory_completeness: "partial".to_string(),
        timeout_ms: timeout.as_millis(),
        last_progress,
        continuation_command: continuation_command.clone(),
        cleanup_run_ref: active_cleanup_run_ref(),
        candidate_count: 0,
        applied_count: 0,
        skipped_count: 1,
        reconciliation_blocker_count: 0,
        reconciliation_command: None,
        unsatisfied_native_contract_count: 0,
        estimated_bytes: 0,
        reclaimed_bytes: 0,
        estimated_inodes: None,
        reclaimed_inodes: None,
        output: serde_json::json!({
            "category": metadata.category,
            "outcome": "timed_out",
            "timeout_ms": timeout.as_millis(),
            "continuation_command": continuation_command,
        }),
    }
}

/// Replay one incomplete aggregate category with the exact policy supplied to
/// the owning command. A specialist command cannot carry aggregate-only policy
/// such as `--include-untagged`, retention overrides, or pagination state.
fn cleanup_category_replay_command(
    metadata: CleanupInventoryCategoryMetadata,
    args: &CleanupArgs,
) -> String {
    let mut command = "homeboy cleanup".to_string();
    command.push_str(&format!(" --include {}", metadata.include_arg));
    if !args.exclude.is_empty() {
        command.push_str(&format!(
            " --exclude {}",
            args.exclude
                .iter()
                .map(cleanup_category_arg_name)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if args.include_untagged {
        command.push_str(" --include-untagged");
    }
    if args.apply {
        command.push_str(" --apply");
    }
    if let Some(days) = args.older_than_days {
        command.push_str(&format!(" --older-than-days {days}"));
    }
    if let Some(days) = args.runtime_tmp_managed_older_than_days {
        command.push_str(&format!(" --runtime-tmp-managed-older-than-days {days}"));
    }
    if let Some(limit) = args.limit {
        command.push_str(&format!(" --limit {limit}"));
    }
    if let Some(cursor) = &args.cursor {
        command.push_str(&format!(" --cursor {}", posix_quote_arg(cursor)));
    }
    if args.full {
        command.push_str(" --full");
    }
    command
}

fn cleanup_category_process_failure(
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    timeout: Duration,
    last_progress: Option<String>,
    message: String,
) -> CleanupInventoryCategory {
    let mut category = cleanup_category_failure(
        metadata,
        apply,
        None,
        None,
        homeboy::core::Error::internal_unexpected(message),
    );
    category.timeout_ms = timeout.as_millis();
    category.last_progress = last_progress;
    category
}

/// Run a category that cannot plan without the observation store, gating on a
/// single probed availability answer.
///
/// When the store is unavailable the category is reported as skipped with a
/// reason that names the store-independent categories, instead of attempting
/// its own open and surfacing an undifferentiated failure. At zero free inodes
/// that open cannot succeed and is itself another write against a filesystem
/// with nothing left (#11127, #10603).
fn isolate_store_backed_cleanup_category_bounded(
    categories: &mut Vec<CleanupInventoryCategory>,
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    args: &CleanupArgs,
    deadline: Option<SystemTime>,
    store: &cleanup::StoreAvailability,
    action: impl FnOnce() -> homeboy::core::Result<Vec<CleanupInventoryCategory>>,
) {
    match store.skip_reason() {
        Some(reason) => {
            let category = store_unavailable_category(metadata, apply, store, reason);
            report_cleanup_progress(serde_json::json!({
                "phase": "category_failed",
                "category": metadata.category,
                "outcome": category.outcome.clone(),
                "continuation_command": category.continuation_command.clone(),
            }));
            categories.push(category);
        }
        None => isolate_cleanup_category_bounded(
            categories,
            metadata,
            apply,
            args,
            deadline,
            CleanupCategoryCommandOverrides::default(),
            action,
        ),
    }
}

/// A category skipped because the observation store could not be opened.
///
/// Reported as a failure, not a silent skip: the operator asked for cleanup and
/// part of it did not happen. The `failure.code` carries the store's own error
/// code, so `storage.exhausted` stays distinguishable all the way out to the
/// command envelope.
fn store_unavailable_category(
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    store: &cleanup::StoreAvailability,
    reason: String,
) -> CleanupInventoryCategory {
    let (code, retryable) = match store {
        cleanup::StoreAvailability::Available => ("observation_store.unavailable", None),
        // Retrying an exhausted filesystem changes nothing until capacity is
        // reclaimed; any other fault might clear on its own.
        cleanup::StoreAvailability::Unavailable {
            code,
            storage_exhausted,
            ..
        } => (code.as_str(), Some(!storage_exhausted)),
    };
    CleanupInventoryCategory {
        category: metadata.category.to_string(),
        canonical_cleanup_command: metadata.canonical_cleanup_command(apply),
        specialist_command: metadata.specialist_command(apply).to_string(),
        included: true,
        skipped: true,
        skip_reason: Some(reason.clone()),
        failure: Some(CleanupInventoryCategoryFailure {
            code: code.to_string(),
            message: reason,
            retryable,
        }),
        outcome: "failed".to_string(),
        inventory_completeness: "partial".to_string(),
        timeout_ms: 0,
        last_progress: None,
        continuation_command: metadata.canonical_cleanup_command(apply),
        cleanup_run_ref: active_cleanup_run_ref(),
        candidate_count: 0,
        applied_count: 0,
        skipped_count: 1,
        reconciliation_blocker_count: 0,
        reconciliation_command: None,
        unsatisfied_native_contract_count: 0,
        estimated_bytes: 0,
        reclaimed_bytes: 0,
        estimated_inodes: None,
        reclaimed_inodes: None,
        output: serde_json::to_value(store).unwrap_or(Value::Null),
    }
}

fn cleanup_error_message(error: &homeboy::core::Error) -> String {
    if error.code == homeboy::core::error::ErrorCode::InternalIoError
        || error.is_storage_exhausted()
    {
        if let Some(cause) = error.details["error"].as_str() {
            return match error.details["context"].as_str() {
                Some(context) => format!("{context}: {cause}"),
                None => cause.to_string(),
            };
        }
    }
    error.message.clone()
}

fn cleanup_category_failure(
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    canonical_cleanup_command: Option<&str>,
    specialist_command: Option<&str>,
    error: homeboy::core::Error,
) -> CleanupInventoryCategory {
    let canonical_cleanup_command = canonical_cleanup_command
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| metadata.canonical_cleanup_command(apply));
    let specialist_command =
        specialist_command.unwrap_or_else(|| metadata.specialist_command(apply));
    // Metadata represents a family of runner-specific commands. Without an
    // observed runner ID, retry the executable aggregate command instead.
    let specialist_command = if specialist_command.contains("<runner>") {
        canonical_cleanup_command.clone()
    } else {
        specialist_command.to_string()
    };
    let message = cleanup_error_message(&error);
    CleanupInventoryCategory {
        category: metadata.category.to_string(),
        canonical_cleanup_command,
        continuation_command: specialist_command.clone(),
        specialist_command,
        included: true,
        skipped: true,
        skip_reason: Some(message.clone()),
        failure: Some(CleanupInventoryCategoryFailure {
            code: error.code.as_str().to_string(),
            message,
            retryable: error.retryable,
        }),
        outcome: "failed".to_string(),
        inventory_completeness: "partial".to_string(),
        timeout_ms: 0,
        last_progress: None,
        cleanup_run_ref: active_cleanup_run_ref(),
        candidate_count: 0,
        applied_count: 0,
        skipped_count: 1,
        reconciliation_blocker_count: 0,
        reconciliation_command: None,
        unsatisfied_native_contract_count: 0,
        estimated_bytes: 0,
        reclaimed_bytes: 0,
        estimated_inodes: None,
        reclaimed_inodes: None,
        output: error.details,
    }
}

struct CleanupCategorySelection {
    include: Vec<CleanupCategoryArg>,
    exclude: Vec<CleanupCategoryArg>,
}

/// Categories a bare `homeboy cleanup` deliberately does not sweep.
///
/// Everything else in the aggregate reclaims bytes Homeboy produced as a
/// byproduct of its own work — scratch, build targets, temp trees, crash
/// residue, remote workspaces. `runner-downloads` is different in kind: every
/// byte under `<artifact-root>/runner` is the result of a fetch an operator
/// asked for, and `homeboy runs artifact get` hands that exact path back to
/// them as the location of their file. The predicate in
/// [`homeboy::core::observation::runs_service::cleanup_runner_downloads`] proves
/// the bytes are old and unclaimed, but it cannot prove the operator is *done*
/// with them, because the single writer emits the same name shape for an
/// operator pull and for an internal auto-fetch (#10564).
///
/// Until the writer tags its output, an explicit `--include runner-downloads`
/// is the honest contract: being absent from a default sweep is cheap and
/// reversible, and a wrong delete is neither. The category stays fully visible
/// in `homeboy cleanup retained-storage`, which names the reclaim command.
const OPT_IN_ONLY_CATEGORIES: &[CleanupCategoryArg] = &[CleanupCategoryArg::RunnerDownloads];

impl CleanupCategorySelection {
    fn new(include: Vec<CleanupCategoryArg>, exclude: Vec<CleanupCategoryArg>) -> Self {
        Self { include, exclude }
    }

    fn includes(&self, category: CleanupCategoryArg) -> bool {
        let selected = if self.include.is_empty() {
            !OPT_IN_ONLY_CATEGORIES.contains(&category)
        } else {
            self.include.contains(&category)
        };
        selected && !self.exclude.contains(&category)
    }
}

#[derive(Debug, Serialize)]
struct RepoArtifactRootDiagnostic {
    scope: &'static str,
    path: Option<String>,
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<cleanup::ArtifactCleanupOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<String>,
}

fn repo_artifacts_category(
    apply: bool,
    deadline: Option<SystemTime>,
    cursor: Option<&str>,
    limit: usize,
    command_limit: Option<usize>,
) -> homeboy::core::Result<CleanupInventoryCategory> {
    let cursor = cursor
        .map(cleanup::parse_artifact_cleanup_cursor)
        .transpose()?;
    // Cleanup needs only persisted local paths. Full component resolution can
    // enrich checkout-less releases through the network, which is unrelated to
    // artifact inventory and can consume the entire bounded category wall.
    let configured_roots: Vec<PathBuf> = homeboy::core::component::registered_base()
        .unwrap_or_default()
        .into_iter()
        .map(|component| PathBuf::from(component.local_path))
        .collect();
    let include_source_checkout = configured_roots.is_empty();
    let mut collected_roots =
        repo_artifact_roots(configured_roots, include_source_checkout, apply, limit);
    if let Some(cursor) = &cursor {
        // Resume at the cursor's root and continue through the roots after it
        // in the same pass, so a finished root never sends the next pass back
        // to the first one (#19627).
        let cursor_root = PathBuf::from(&cursor.root);
        let start = collected_roots
            .roots
            .iter()
            .position(|(_, options)| options.path.as_ref() == Some(&cursor_root))
            .ok_or_else(|| {
                homeboy::core::Error::validation_invalid_argument(
                    "cursor",
                    "artifact cleanup cursor does not match a configured cleanup root",
                    None,
                    None,
                )
            })?;
        collected_roots.roots.drain(..start);
        collected_roots.roots[0].1.cursor = Some(cursor.clone());
    }
    let mut output = cleanup_repo_artifact_roots(collected_roots.roots, deadline);
    output.diagnostics.extend(collected_roots.diagnostics);
    // Fall back to the source checkout when no configured root was scanned,
    // whether each one failed or was skipped as a non-git directory.
    if !include_source_checkout
        && output
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.output.is_none())
    {
        let source_roots = repo_artifact_roots(Vec::new(), true, apply, limit);
        let source_output = cleanup_repo_artifact_roots(source_roots.roots, deadline);
        output.candidate_count += source_output.candidate_count;
        output.applied_count += source_output.applied_count;
        output.skipped_count += source_output.skipped_count;
        output.estimated_bytes += source_output.estimated_bytes;
        output.reclaimed_bytes += source_output.reclaimed_bytes;
        output.diagnostics.extend(source_output.diagnostics);
    }
    let failure_count = output
        .diagnostics
        .iter()
        .filter(|diagnostic| !diagnostic.success)
        .count();
    let partial_inventory = output
        .diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.output.as_ref())
        .any(|output| !output.scan_complete);
    Ok(CleanupInventoryCategory {
        category: REPO_ARTIFACTS_METADATA.category.to_string(),
        canonical_cleanup_command: repo_artifacts_command(apply, command_limit),
        specialist_command: REPO_ARTIFACTS_METADATA
            .specialist_command(apply)
            .to_string(),
        included: true,
        skipped: output.candidate_count == 0
            && output
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.output.is_none()),
        skip_reason: (failure_count > 0)
            .then(|| format!("{failure_count} owned cleanup root(s) could not be inspected")),
        failure: (failure_count > 0 || partial_inventory).then(|| {
            CleanupInventoryCategoryFailure {
                code: "cleanup.partial_inventory".to_string(),
                message: if partial_inventory {
                    "repo artifact inventory reached its bounded worktree scan budget".to_string()
                } else {
                    repo_artifact_failure_message(failure_count, &output.diagnostics)
                },
                retryable: Some(true),
            }
        }),
        outcome: if partial_inventory {
            CLEANUP_CATEGORY_OUTCOME_TIMED_OUT
        } else if failure_count > 0 {
            "failed"
        } else {
            "completed"
        }
        .to_string(),
        inventory_completeness: if failure_count > 0 || partial_inventory {
            "partial"
        } else {
            "complete"
        }
        .to_string(),
        timeout_ms: 0,
        last_progress: None,
        continuation_command: repo_artifact_continuation_command(
            apply,
            command_limit,
            &output.diagnostics,
        )
        .unwrap_or_else(|| repo_artifacts_command(apply, command_limit)),
        cleanup_run_ref: None,
        candidate_count: output.candidate_count,
        applied_count: output.applied_count,
        skipped_count: output.skipped_count + failure_count,
        reconciliation_blocker_count: 0,
        reconciliation_command: None,
        unsatisfied_native_contract_count: 0,
        estimated_bytes: output.estimated_bytes,
        reclaimed_bytes: output.reclaimed_bytes,
        estimated_inodes: None,
        reclaimed_inodes: None,
        output: serde_json::to_value(output.diagnostics).map_err(|error| {
            homeboy::core::Error::internal_json(
                error.to_string(),
                Some("repo_artifacts".to_string()),
            )
        })?,
    })
}

fn repo_artifact_continuation_command(
    apply: bool,
    command_limit: Option<usize>,
    diagnostics: &[RepoArtifactRootDiagnostic],
) -> Option<String> {
    let cursor = diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.output.as_ref())
        .find_map(|output| output.next_cursor.as_ref())?;
    let cursor = serde_json::to_string(cursor).ok()?;
    Some(format!(
        "{} --cursor {}",
        repo_artifacts_command(apply, command_limit),
        posix_quote_arg(&cursor)
    ))
}

fn repo_artifacts_command(apply: bool, command_limit: Option<usize>) -> String {
    let mut command = REPO_ARTIFACTS_METADATA.canonical_cleanup_command(apply);
    if let Some(limit) = command_limit {
        command.push_str(&format!(" --limit {limit}"));
    }
    command
}

struct RepoArtifactRootsCleanup {
    diagnostics: Vec<RepoArtifactRootDiagnostic>,
    candidate_count: usize,
    applied_count: usize,
    skipped_count: usize,
    estimated_bytes: u64,
    reclaimed_bytes: u64,
}

struct RepoArtifactRootCollection {
    roots: Vec<(&'static str, ArtifactCleanupOptions)>,
    diagnostics: Vec<RepoArtifactRootDiagnostic>,
}

/// Roots run in order against one shared deadline: each root may spend all of
/// the time the roots before it left, and the first root that stops on the
/// deadline ends the pass with its cursor.
fn cleanup_repo_artifact_roots(
    roots: Vec<(&'static str, ArtifactCleanupOptions)>,
    deadline: Option<SystemTime>,
) -> RepoArtifactRootsCleanup {
    let mut output = RepoArtifactRootsCleanup {
        diagnostics: Vec::new(),
        candidate_count: 0,
        applied_count: 0,
        skipped_count: 0,
        estimated_bytes: 0,
        reclaimed_bytes: 0,
    };
    for (scope, mut options) in roots {
        if let Some(deadline) = deadline {
            // Leave the category enough headroom to serialize its result
            // after the last root returns.
            options.max_scan_duration = Some(
                deadline
                    .duration_since(SystemTime::now())
                    .unwrap_or(Duration::ZERO)
                    .saturating_sub(REPO_ARTIFACT_REPORTING_HEADROOM),
            );
        }
        match cleanup::cleanup_repo_artifacts(options) {
            Ok(root_output) => {
                let scan_complete = root_output.scan_complete;
                output.candidate_count += root_output.candidate_count;
                output.applied_count += root_output.applied_count;
                output.skipped_count += root_output.skipped_count;
                output.estimated_bytes += root_output.estimated_bytes;
                output.reclaimed_bytes += root_output.reclaimed_bytes;
                output.diagnostics.push(RepoArtifactRootDiagnostic {
                    scope,
                    path: Some(root_output.root.clone()),
                    success: true,
                    output: Some(root_output),
                    error: None,
                    skip_reason: None,
                });
                if !scan_complete {
                    break;
                }
            }
            Err(error) => output.diagnostics.push(RepoArtifactRootDiagnostic {
                scope,
                path: None,
                success: false,
                output: None,
                error: Some(error.message),
                skip_reason: None,
            }),
        }
    }
    output
}

fn repo_artifact_failure_message(
    failure_count: usize,
    diagnostics: &[RepoArtifactRootDiagnostic],
) -> String {
    let summary = format!("{failure_count} owned cleanup root(s) could not be inspected");
    let Some(first) = diagnostics.iter().find(|diagnostic| !diagnostic.success) else {
        return summary;
    };
    let error = first.error.as_deref().unwrap_or("unknown error");
    match &first.path {
        Some(path) => format!("{summary}; first: {path}: {error}"),
        None => format!("{summary}; first: {error}"),
    }
}

/// Skip reason for a configured repo-artifact root outside any git checkout.
const REPO_ARTIFACT_SKIP_NOT_A_GIT_CHECKOUT: &str = "not_a_git_checkout";

fn repo_artifact_roots(
    configured_roots: Vec<PathBuf>,
    include_source_checkout: bool,
    apply: bool,
    limit: usize,
) -> RepoArtifactRootCollection {
    let mut collection = RepoArtifactRootCollection {
        roots: Vec::new(),
        diagnostics: Vec::new(),
    };
    let mut seen = HashSet::new();
    for path in configured_roots {
        if !path.is_absolute() {
            collection.diagnostics.push(RepoArtifactRootDiagnostic {
                scope: "configured_component",
                path: Some(path.to_string_lossy().to_string()),
                success: false,
                output: None,
                error: Some("configured component local_path must be absolute".to_string()),
                skip_reason: None,
            });
            continue;
        }
        let Some(repository_root) = homeboy::core::git::repo_root(&path) else {
            // A deployed plugin, a removed worktree, or any other root outside
            // a git checkout owns no repository artifacts. It is a named skip,
            // not a failed root, so the category still completes (#17394,
            // #19831).
            collection.diagnostics.push(RepoArtifactRootDiagnostic {
                scope: "configured_component",
                path: Some(path.to_string_lossy().to_string()),
                success: true,
                output: None,
                error: None,
                skip_reason: Some(REPO_ARTIFACT_SKIP_NOT_A_GIT_CHECKOUT.to_string()),
            });
            continue;
        };
        let root = std::fs::canonicalize(&repository_root).unwrap_or(repository_root);
        if seen.insert(root.clone()) {
            collection.roots.push((
                "configured_component",
                ArtifactCleanupOptions {
                    path: Some(root),
                    scope: ArtifactCleanupScope::RepositoryWorktrees,
                    apply,
                    self_artifacts: false,
                    temp_roots: Vec::new(),
                    sort: ArtifactCleanupSort::Discovery,
                    limit: Some(limit),
                    cursor: None,
                    merged_only: false,
                    min_age_days: None,
                    include_active_worktrees: false,
                    max_scan_duration: None,
                },
            ));
        }
    }
    if include_source_checkout {
        collection.roots.push((
            "homeboy_source_checkout",
            ArtifactCleanupOptions {
                path: None,
                scope: ArtifactCleanupScope::RepositoryWorktrees,
                apply,
                self_artifacts: true,
                temp_roots: Vec::new(),
                sort: ArtifactCleanupSort::Discovery,
                limit: Some(limit),
                cursor: None,
                merged_only: false,
                min_age_days: None,
                include_active_worktrees: false,
                max_scan_duration: None,
            },
        ));
    }
    collection
}

/// Share the category's remaining wall-clock across the roots it must visit.
///
/// A single large root can exceed the whole category budget on its own, so
/// every root gets a bounded slice and stops at a worktree boundary with its
/// progress intact. Previously each root scanned unbounded until the category
/// wall killed the process, discarding everything it had reclaimed (#12727).
/// Convert the aggregate's category wall into a sweep budget that expires
/// early enough for runtime-temp to release its lock and report.
///
/// Reaching the category wall itself is fatal to the lock: the supervisor
/// SIGKILLs the category child, no destructor runs, and the `.cleanup.lock`
/// directory survives with a now-dead owner PID recorded in it (#14221).
fn runtime_tmp_scan_deadline(deadline: Option<SystemTime>) -> Option<Instant> {
    let remaining = deadline?
        .duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO)
        .saturating_sub(RUNTIME_TMP_REPORTING_HEADROOM);
    Instant::now().checked_add(remaining)
}

/// Categories that executed and removed at least one resource.
///
/// Counted in categories, deliberately not in resources: a directory-level
/// atomic cleanup removes many resources in one operation, and folding that into
/// a resource-unit field made a complete sweep read as a partial one (#9483).
fn applied_category_count(categories: &[CleanupInventoryCategory]) -> usize {
    categories
        .iter()
        .filter(|category| category.applied_count > 0)
        .count()
}

struct CleanupCategoryMetrics {
    candidate_count: usize,
    applied_count: usize,
    skipped_count: usize,
    estimated_bytes: u64,
    reclaimed_bytes: u64,
}

struct CleanupCategoryCommands {
    category: &'static str,
    apply: bool,
    canonical_cleanup_command: String,
    specialist_command: String,
}

/// Outcome marker for an *apply* that named candidates and reclaimed none of
/// them.
///
/// Distinct from `completed` because "nothing to do" and "something to do that
/// this pass did not do" are different operator answers. Collapsing them is
/// what let an apply report `succeeded` alongside a 143 MB candidate it never
/// removed (#14222). It is not a failure — the run is healthy and the category
/// is resumable through its specialist command — so it never fails the sweep
/// and never changes the exit code.
///
/// A dry run naturally applies nothing, so this marker is apply-only.
const CLEANUP_CATEGORY_OUTCOME_NO_EFFECT: &str = "no_effect";

/// Outcome marker for a category holding at least one unsatisfied
/// provider-declared native contract.
///
/// Distinct from `completed`: a satisfied probe that finds zero candidates is
/// a genuine clean result, while an unsatisfied contract means the provider
/// could not even run its own probe, so `candidate_count` proves nothing about
/// what is actually reclaimable. Reporting that as `completed` is what let a
/// 107 GB runtime database with ~99 GB of live payload stay invisible behind
/// `candidate_count: 0` (#14955). Takes priority over `no_effect` when both
/// conditions hold, since the broken probe is the more fundamental problem.
const CLEANUP_CATEGORY_OUTCOME_CONTRACT_UNSATISFIED: &str = "contract_unsatisfied";

fn category_outcome(apply: bool, metrics: &CleanupCategoryMetrics) -> String {
    if apply && metrics.candidate_count > 0 && metrics.applied_count == 0 {
        CLEANUP_CATEGORY_OUTCOME_NO_EFFECT.to_string()
    } else {
        "completed".to_string()
    }
}

fn cleanup_detail_budget(limit: Option<i64>) -> OutputBudget {
    let mut budget = OutputBudget::COLLECTION;
    if let Some(limit) = limit.and_then(|limit| usize::try_from(limit).ok()) {
        budget.max_items = budget.max_items.min(limit);
    }
    budget
}

/// Without `--full`, every evidence list in a category's output is a bounded
/// collection, so the default output stays finite however many runs or
/// artifacts a pass touched. Each bounded list gains a `<field>_truncation`
/// disclosure; counts and totals are already in the category metrics. An
/// unbounded list made the hourly `homeboy.retention` workflow step exceed its
/// output limit and fail every pass.
fn bound_category_evidence(
    value: &mut Value,
    budget: OutputBudget,
    continue_command: &str,
    export_command: &str,
) {
    let Value::Object(object) = value else {
        return;
    };
    let mut disclosures = Vec::new();
    for (key, child) in object.iter_mut() {
        match child {
            Value::Array(items) => {
                let total = items.len();
                let (returned, truncation) = homeboy::core::output::budget_json_values(
                    std::mem::take(items).into_iter().map(|mut item| {
                        bound_category_evidence(
                            &mut item,
                            budget,
                            continue_command,
                            export_command,
                        );
                        item
                    }),
                    total,
                    budget,
                    continue_command,
                    export_command,
                );
                *items = returned;
                if truncation.truncated {
                    disclosures.push((format!("{key}_truncation"), truncation));
                }
            }
            Value::Object(_) => {
                bound_category_evidence(child, budget, continue_command, export_command)
            }
            _ => {}
        }
    }
    for (key, truncation) in disclosures {
        object.insert(key, serde_json::to_value(truncation).unwrap_or(Value::Null));
    }
}

fn category_from_output<T: Serialize>(
    metadata: CleanupInventoryCategoryMetadata,
    apply: bool,
    metrics: CleanupCategoryMetrics,
    output: T,
) -> homeboy::core::Result<CleanupInventoryCategory> {
    category_from_command(
        CleanupCategoryCommands {
            category: metadata.category,
            apply,
            canonical_cleanup_command: metadata.canonical_cleanup_command(apply),
            specialist_command: metadata.specialist_command(apply).to_string(),
        },
        metrics,
        output,
    )
}

fn external_storage_category(
    output: cleanup::ExternalStorageCleanupOutput,
    apply: bool,
) -> homeboy::core::Result<Vec<CleanupInventoryCategory>> {
    let inventory_complete = output.inventory_complete;
    let unsatisfied_native_contract_count = output.unsatisfied_native_contracts.len();
    category_from_output(
        EXTERNAL_STORAGE_METADATA,
        apply,
        CleanupCategoryMetrics {
            candidate_count: output.candidate_count,
            applied_count: output.applied_count,
            skipped_count: output.skipped_count,
            estimated_bytes: output.estimated_bytes,
            reclaimed_bytes: output.reclaimed_bytes,
        },
        output,
    )
    .map(|mut category| {
        if !inventory_complete {
            category.inventory_completeness = "partial".to_string();
        }
        category.unsatisfied_native_contract_count = unsatisfied_native_contract_count;
        if unsatisfied_native_contract_count > 0 {
            // A declared capability the provider could not execute makes
            // `candidate_count` unable to prove a clean root: reclaimable
            // bytes may exist behind it and would otherwise stay invisible
            // behind `completed` (#14955).
            category.outcome = CLEANUP_CATEGORY_OUTCOME_CONTRACT_UNSATISFIED.to_string();
        }
        vec![category]
    })
}

fn category_from_command<T: Serialize>(
    commands: CleanupCategoryCommands,
    metrics: CleanupCategoryMetrics,
    output: T,
) -> homeboy::core::Result<CleanupInventoryCategory> {
    Ok(CleanupInventoryCategory {
        category: commands.category.to_string(),
        canonical_cleanup_command: commands.canonical_cleanup_command,
        continuation_command: commands.specialist_command.clone(),
        specialist_command: commands.specialist_command,
        included: true,
        skipped: false,
        skip_reason: None,
        failure: None,
        outcome: category_outcome(commands.apply, &metrics),
        inventory_completeness: "complete".to_string(),
        timeout_ms: 0,
        last_progress: None,
        cleanup_run_ref: None,
        candidate_count: metrics.candidate_count,
        applied_count: metrics.applied_count,
        skipped_count: metrics.skipped_count,
        reconciliation_blocker_count: 0,
        reconciliation_command: None,
        unsatisfied_native_contract_count: 0,
        estimated_bytes: metrics.estimated_bytes,
        reclaimed_bytes: metrics.reclaimed_bytes,
        estimated_inodes: None,
        reclaimed_inodes: None,
        output: serde_json::to_value(output).map_err(|err| {
            homeboy::core::Error::internal_json(
                err.to_string(),
                Some(commands.category.to_string()),
            )
        })?,
    })
}

fn task_worktrees_category(
    output: WorktreeCleanupOutput,
    apply: bool,
) -> homeboy::core::Result<CleanupInventoryCategory> {
    let reconciliation_blocker_count = output.counts.reconciliation_blockers;
    let reconciliation_command = super::worktree::inventory_apply_reconciles_skipped(&output)
        .then(|| super::worktree::INVENTORY_APPLY_COMMAND.to_string());
    let mut category = category_from_output(
        TASK_WORKTREES_METADATA,
        apply,
        CleanupCategoryMetrics {
            candidate_count: output.counts.candidates,
            applied_count: output.counts.removed + output.counts.branches_deleted,
            skipped_count: output.counts.skipped,
            estimated_bytes: output.counts.estimated_bytes,
            reclaimed_bytes: output.counts.reclaimed_bytes,
        },
        output,
    )?;
    category.reconciliation_blocker_count = reconciliation_blocker_count;
    category.reconciliation_command = reconciliation_command;
    if let Some(continuation) = category.output.get("continuation").and_then(Value::as_str) {
        category.inventory_completeness = "partial".to_string();
        category.continuation_command = continuation.to_string();
    }
    Ok(category)
}

fn persisted_artifacts_category(
    apply: bool,
    limit: usize,
) -> homeboy::core::Result<CleanupInventoryCategory> {
    let store = homeboy::core::observation::ObservationStore::open_initialized()?;
    let (payload_count, payload_bytes) = store.sweep_metadata_payloads(apply)?;
    let (removed_count, removed_bytes) = if apply {
        (payload_count, payload_bytes)
    } else {
        (0, 0)
    };
    let resources = cleanup_executor_evidence(&store, apply, limit)?;
    category_from_output(
        PERSISTED_RUN_ARTIFACTS_METADATA,
        apply,
        CleanupCategoryMetrics {
            candidate_count: payload_count + resources.cleanup_candidate_count,
            applied_count: removed_count + resources.applied_count,
            skipped_count: resources.skipped_count,
            estimated_bytes: payload_bytes.saturating_add(resources.estimated_bytes),
            reclaimed_bytes: removed_bytes.saturating_add(resources.reclaimed_bytes),
        },
        serde_json::json!({
            "metadata_payloads": {
                "planned_file_count": payload_count,
                "removed_file_count": removed_count,
                "planned_size_bytes": payload_bytes,
                "removed_size_bytes": removed_bytes,
            },
            "resource_lifecycle": resources,
        }),
    )
}

fn automatic_category_cursor(
    pass: Option<&cleanup::AutomaticRetentionPass>,
    category: CleanupCategoryArg,
    sweep: &CleanupSweep,
) -> Option<String> {
    let pass = pass?;
    match category {
        CleanupCategoryArg::ControllerScratch => None, // Checkpoints in its own index.
        CleanupCategoryArg::RemoteLabWorkspaces => {
            Some(serde_json::to_string(pass.remote_workspace_cursors()).expect("cursor map"))
        }
        _ => {
            let cursor = pass.category_cursor(cleanup_category_metadata(category).category)?;
            if category == CleanupCategoryArg::TerminalRuns
                && !runs_service::terminal_run_cursor_matches_policy(
                    cursor,
                    sweep.terminal_run_age_policy(),
                )
            {
                return None;
            }
            Some(cursor.to_owned())
        }
    }
}

fn save_automatic_category_cursor(
    pass: &mut cleanup::AutomaticRetentionPass,
    category: CleanupCategoryArg,
    rows: &[CleanupInventoryCategory],
) {
    match category {
        CleanupCategoryArg::ControllerScratch => return,
        CleanupCategoryArg::RemoteLabWorkspaces => {
            save_remote_workspace_cursors(pass, rows);
            return;
        }
        _ => {}
    }
    let name = cleanup_category_metadata(category).category;
    let Some(row) = rows.iter().find(|row| {
        row.category == name
            && row.failure.is_none()
            && row.outcome != CLEANUP_PHASE_OUTCOME_DEFERRED
    }) else {
        return;
    };
    if let Some(next) = row.output.get("next_cursor").and_then(Value::as_str) {
        pass.set_category_cursor(name, Some(next));
    } else if row.inventory_completeness == "complete" {
        pass.set_category_cursor(name, None);
    }
}

fn save_remote_workspace_cursors(
    pass: &mut cleanup::AutomaticRetentionPass,
    categories: &[CleanupInventoryCategory],
) {
    for category in categories {
        if category.category != "remote_lab_workspaces" || category.failure.is_some() {
            continue;
        }
        let output = &category.output;
        if let (Some(runner_id), Some(complete)) = (
            output["runner_id"].as_str(),
            output["scan_complete"].as_bool(),
        ) {
            let cursor = if complete {
                None
            } else {
                output["continuation_cursor"].as_str().map(str::to_string)
            };
            pass.set_remote_workspace_cursor(runner_id.to_string(), cursor);
        }
    }
}

/// Keep the size a category's pass measured, when it inspected everything.
fn save_category_size(
    pass: &mut cleanup::AutomaticRetentionPass,
    category: CleanupCategoryArg,
    categories: &[CleanupInventoryCategory],
) {
    let name = cleanup_category_metadata(category).category;
    let Some(output) = categories
        .iter()
        .rfind(|row| row.category == name && row.failure.is_none())
        .map(|row| &row.output)
        .filter(|output| output["truncated"] == false)
    else {
        return;
    };
    let size = |root: &Value, path: &str| {
        Some((
            root[path].as_str()?.to_string(),
            root["retained_size_bytes"].as_u64()?,
        ))
    };
    let bytes_by_root: BTreeMap<String, u64> = match category {
        CleanupCategoryArg::LeakedTestHomes => output["roots"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|root| root["inspected"] == true)
            .filter_map(|root| size(root, "path"))
            .collect(),
        CleanupCategoryArg::ReleaseArtifacts if output["root_inspected"] == true => {
            size(output, "root").into_iter().collect()
        }
        _ => return,
    };
    if !bytes_by_root.is_empty() {
        pass.set_category_size(name, bytes_by_root);
    }
}

fn remote_lab_workspace_categories(
    policy: CleanupPolicy,
    apply: bool,
    cursor: Option<&str>,
    deadline: Option<SystemTime>,
) -> homeboy::core::Result<Vec<CleanupInventoryCategory>> {
    let mut categories = Vec::new();
    let deadline = deadline.map(|deadline| {
        Instant::now()
            + deadline
                .duration_since(SystemTime::now())
                .unwrap_or_default()
    });
    for configured in runner::list()? {
        // A runner not started this pass keeps its saved cursor, so stopping
        // here only defers it; starting it past the deadline would overrun.
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        // Connectivity is all this needs: the session projection, probed
        // within the category deadline, not a full status that queries the
        // runner daemon's jobs and freshness over the network.
        let probe_deadline =
            Instant::now() + homeboy::runner::readonly_probe::readonly_probe_timeout();
        let status = runner::persisted_status_until(
            &configured.id,
            deadline.map_or(probe_deadline, |deadline| deadline.min(probe_deadline)),
        )?;
        if !remote_workspace_cleanup_connected(&status) {
            categories.push(CleanupInventoryCategory {
                category: "remote_lab_workspaces".to_string(),
                canonical_cleanup_command: REMOTE_LAB_WORKSPACES_METADATA
                    .canonical_cleanup_command(apply),
                specialist_command: format!(
                    "homeboy runner workspace prune {}",
                    posix_quote_arg(&status.runner_id)
                ),
                included: true,
                skipped: true,
                skip_reason: Some("runner is not connected".to_string()),
                failure: None,
                outcome: "completed".to_string(),
                inventory_completeness: "complete".to_string(),
                timeout_ms: 0,
                last_progress: None,
                continuation_command: REMOTE_LAB_WORKSPACES_METADATA
                    .canonical_cleanup_command(apply),
                cleanup_run_ref: None,
                candidate_count: 0,
                applied_count: 0,
                skipped_count: 1,
                reconciliation_blocker_count: 0,
                reconciliation_command: None,
                unsatisfied_native_contract_count: 0,
                estimated_bytes: 0,
                reclaimed_bytes: 0,
                estimated_inodes: None,
                reclaimed_inodes: None,
                output: serde_json::json!({ "runner_id": status.runner_id, "connected": status.connected }),
            });
            continue;
        }
        let output = match prune_automatic_workspace_page(
            &status.runner_id,
            workspace_prune_page_options(policy, apply, cursor, &status.runner_id, deadline),
        ) {
            Ok((output, _)) => output,
            Err(error) => {
                categories.push(cleanup_category_failure(
                    REMOTE_LAB_WORKSPACES_METADATA,
                    apply,
                    None,
                    Some(&runner_workspace_specialist_command(
                        &status.runner_id,
                        apply,
                    )),
                    error,
                ));
                continue;
            }
        };
        categories.push(remote_workspace_category(output, apply)?);
    }
    // Roots this host materialized Lab workspaces into are local: no session
    // to probe, and no controller-side runner config names them.
    for root in runner::lab_host_workspace_roots()? {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        let runner_id = runner::lab_host_runner_id(&root);
        categories.push(
            match prune_automatic_workspace_page(
                &runner_id,
                workspace_prune_page_options(policy, apply, cursor, &runner_id, deadline),
            ) {
                Ok((output, _)) => remote_workspace_category(output, apply)?,
                Err(error) => cleanup_category_failure(
                    REMOTE_LAB_WORKSPACES_METADATA,
                    apply,
                    None,
                    Some(&runner_workspace_specialist_command(&runner_id, apply)),
                    error,
                ),
            },
        );
    }
    Ok(categories)
}

/// One remote workspace prune page for `runner_id`, resuming at that runner's
/// position in `cursors` (the automatic pass's per-runner map, as JSON).
fn workspace_prune_page_options(
    policy: CleanupPolicy,
    apply: bool,
    cursors: Option<&str>,
    runner_id: &str,
    deadline: Option<Instant>,
) -> RunnerWorkspacePruneOptions {
    let cursor = cursors
        .and_then(|cursors| serde_json::from_str::<BTreeMap<String, String>>(cursors).ok())
        .and_then(|mut cursors| cursors.remove(runner_id));
    RunnerWorkspacePruneOptions {
        apply,
        min_age_hours: policy.runner_min_age_hours,
        // A page size, not a delete budget: `--limit` is a record
        // budget for row-driven categories and is deliberately not
        // wired here. See `cleanup::RUNNER_WORKSPACE_PAGE_LIMIT`.
        limit: policy.runner_workspace_page_limit,
        passes: CleanupPolicy::runner_workspace_passes(apply),
        cursor,
        deadline,
        ..RunnerWorkspacePruneOptions::default()
    }
}

fn prune_automatic_workspace_page(
    runner_id: &str,
    mut options: RunnerWorkspacePruneOptions,
) -> homeboy::core::Result<(RunnerWorkspacePruneOutput, i32)> {
    let result = runner::prune_workspaces(runner_id, options.clone());
    // A cursor from an older root or cursor format must not strand this runner.
    if options.cursor.is_some()
        && result.as_ref().is_err_and(|error| {
            error.details.get("field").and_then(Value::as_str) == Some("cursor")
                && error.details.get("problem").and_then(Value::as_str)
                    == Some("workspace prune cursor is invalid for this workspace root")
        })
    {
        options.cursor = None;
        return runner::prune_workspaces(runner_id, options);
    }
    result
}

fn remote_workspace_cleanup_connected(status: &runner::RunnerStatusReport) -> bool {
    status.runner_id != "local" && status.is_connected()
}

fn remote_workspace_category(
    output: RunnerWorkspacePruneOutput,
    apply: bool,
) -> homeboy::core::Result<CleanupInventoryCategory> {
    let command = runner_workspace_specialist_command(&output.runner_id, apply);
    let (estimated_inodes, reclaimed_inodes) =
        (output.total_candidate_inodes, output.total_removed_inodes);
    let mut category = category_from_command(
        CleanupCategoryCommands {
            category: "remote_lab_workspaces",
            apply,
            canonical_cleanup_command: REMOTE_LAB_WORKSPACES_METADATA
                .canonical_cleanup_command(apply),
            specialist_command: command,
        },
        CleanupCategoryMetrics {
            candidate_count: output.total_candidate_count,
            applied_count: output.removed.len(),
            skipped_count: output.skipped.len(),
            estimated_bytes: output.total_candidate_bytes,
            reclaimed_bytes: output.total_removed_bytes,
        },
        output,
    )?;
    category.estimated_inodes = Some(estimated_inodes);
    category.reclaimed_inodes = Some(reclaimed_inodes);
    Ok(category)
}

fn runner_workspace_specialist_command(runner_id: &str, apply: bool) -> String {
    if apply {
        format!(
            "homeboy runner workspace prune {} --apply --passes 10",
            posix_quote_arg(runner_id)
        )
    } else {
        format!(
            "homeboy runner workspace prune {}",
            posix_quote_arg(runner_id)
        )
    }
}

fn runner_binary_cache_categories(
    policy: CleanupPolicy,
    apply: bool,
) -> homeboy::core::Result<Vec<CleanupInventoryCategory>> {
    runner::list()?
        .into_iter()
        .map(|configured| runner_binary_cache_category(policy, &configured.id, apply))
        .collect()
}

fn runner_binary_cache_category(
    policy: CleanupPolicy,
    runner_id: &str,
    apply: bool,
) -> homeboy::core::Result<CleanupInventoryCategory> {
    let specialist_command = format!(
        "homeboy runner cache-prune {}{}",
        posix_quote_arg(runner_id),
        if apply { " --apply" } else { "" }
    );
    let output = match runner::prune_homeboy_binary_cache(
        runner_id,
        RunnerBinaryCachePruneOptions {
            apply,
            min_age_hours: policy.runner_min_age_hours,
        },
    ) {
        Ok((output, _)) => output,
        Err(error) => {
            return Ok(cleanup_category_failure(
                RUNNER_BINARY_CACHES_METADATA,
                apply,
                None,
                Some(&specialist_command),
                error,
            ));
        }
    };
    runner_binary_cache_output_category(output, apply, specialist_command)
}

fn runner_binary_cache_output_category(
    output: RunnerBinaryCachePruneOutput,
    apply: bool,
    specialist_command: String,
) -> homeboy::core::Result<CleanupInventoryCategory> {
    category_from_command(
        CleanupCategoryCommands {
            category: RUNNER_BINARY_CACHES_METADATA.category,
            apply,
            canonical_cleanup_command: RUNNER_BINARY_CACHES_METADATA
                .canonical_cleanup_command(apply),
            specialist_command,
        },
        CleanupCategoryMetrics {
            candidate_count: output.eligible.len(),
            applied_count: output.removed.len(),
            skipped_count: output.skipped.len(),
            estimated_bytes: output.eligible_bytes,
            reclaimed_bytes: output.removed_bytes,
        },
        output,
    )
}

fn cleanup_actionable(
    categories: &[CleanupInventoryCategory],
    apply: bool,
) -> CommandActionableMetadata {
    let mut actionable = CommandActionableMetadata::default();
    for category in categories {
        // The daemon maintenance pass reclaims these on its cadence and
        // resumes their cursors, so a reclaim or resume hint would only send
        // the operator to do by hand what is already scheduled (#18420).
        let reclaimed_by_daemon = storage_maintenance::reclaimed_by_daemon(&category.category);
        if is_bounded_continuation(category) {
            if reclaimed_by_daemon {
                continue;
            }
            // Name the outcome, what is known to remain, and the specialist
            // that owns the category, so a timed-out pass is not read as a
            // clean one (#19627).
            actionable.next_actions.push(
                CommandNextAction::new(
                    format!(
                        "resume {} cleanup ({}: {} measured remaining; specialist: {})",
                        category.category.replace('_', " "),
                        category.outcome,
                        format_bytes(
                            category
                                .estimated_bytes
                                .saturating_sub(category.reclaimed_bytes)
                        ),
                        category.specialist_command
                    ),
                    category.continuation_command.clone(),
                )
                .with_kind(CommandNextActionKind::Repair),
            );
            continue;
        }
        if category.failure.is_some() {
            actionable.next_actions.push(
                CommandNextAction::new(
                    format!("retry {} cleanup", category.category.replace('_', " ")),
                    category.specialist_command.clone(),
                )
                .with_kind(CommandNextActionKind::Repair),
            );
            continue;
        }
        if let Some(command) = &category.reconciliation_command {
            actionable.next_actions.push(
                CommandNextAction::new(
                    format!("reconcile {}", category.category.replace('_', " ")),
                    command.clone(),
                )
                .with_kind(CommandNextActionKind::Repair),
            );
        }
        if category.unsatisfied_native_contract_count > 0 {
            // Unlike a reconciliation blocker, homeboy has no command that
            // fixes a broken provider-declared contract -- that repair lives
            // in the extension. The action points at the category's own
            // evidence, which carries the contract id, failed invocation, and
            // observed failure (#14955).
            actionable.next_actions.push(
                CommandNextAction::new(
                    format!(
                        "investigate {} native contract",
                        category.category.replace('_', " ")
                    ),
                    category.specialist_command.clone(),
                )
                .with_kind(CommandNextActionKind::Repair),
            );
        }
        if category.skipped || category.candidate_count == 0 || reclaimed_by_daemon {
            continue;
        }
        actionable.next_actions.push(CommandNextAction::new(
            format!("{} cleanup", category.category.replace('_', " ")),
            if category.category == REPO_ARTIFACTS_METADATA.category {
                apply_command(&category.canonical_cleanup_command)
            } else if apply {
                category.specialist_command.clone()
            } else {
                apply_command(&category.specialist_command)
            },
        ));
    }
    actionable
}

fn apply_command(command: &str) -> String {
    if command.contains(" --apply") {
        command.to_string()
    } else {
        format!("{command} --apply")
    }
}

pub(crate) fn render_artifact_cleanup_summary(payload: &Value) -> Option<String> {
    let payload = if payload.get("command").and_then(Value::as_str)? == "cleanup.resources" {
        payload.get("artifacts")?
    } else {
        payload
    };

    if payload.get("command").and_then(Value::as_str)? != "cleanup.artifacts" {
        return None;
    }

    let mode = payload.get("mode").and_then(Value::as_str)?;
    let root = payload.get("root").and_then(Value::as_str).unwrap_or(".");
    let candidate_count = payload
        .get("candidate_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let applied_count = payload
        .get("applied_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let remaining_count = payload
        .get("remaining_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let skipped_count = payload
        .get("skipped_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let scan_complete = payload
        .get("scan_complete")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let inspected_count = payload
        .get("inspected_count")
        .and_then(Value::as_u64)
        .unwrap_or(candidate_count);
    let size_estimates_complete = payload
        .get("size_estimates_complete")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let estimated_bytes = payload
        .get("estimated_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reclaimed_bytes = payload
        .get("reclaimed_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let observed_filesystem_delta = payload
        .get("observed_filesystem_available_delta_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut lines = vec![
        "Artifact cleanup summary".to_string(),
        format!(
            "Mode: {}",
            if mode == "apply" { "apply" } else { "dry run" }
        ),
        format!("Root: {root}"),
        format!("Candidates: {candidate_count}"),
        format!(
            "Inventory: {} ({inspected_count} artifact paths inspected)",
            if scan_complete { "complete" } else { "partial" }
        ),
        format!("Applied: {applied_count}"),
        format!("Remaining candidates: {remaining_count}"),
        format!(
            "{}: {}",
            if size_estimates_complete {
                "Estimated reclaimable"
            } else {
                "Measured candidate size (partial; pressure sizes omitted)"
            },
            format_bytes(estimated_bytes)
        ),
        format!(
            "Estimated reclaimable (allocated): {}",
            format_bytes(allocated_total(payload, "estimated_allocated_bytes"))
        ),
        format!("Reclaimed: {}", format_bytes(reclaimed_bytes)),
        format!(
            "Reclaimed (allocated): {}",
            format_bytes(allocated_total(payload, "reclaimed_allocated_bytes"))
        ),
        format!(
            "Observed filesystem availability increase: {}",
            format_bytes(observed_filesystem_delta)
        ),
        format!("Skipped: {skipped_count}"),
    ];

    for (reason, count) in skipped_counts_by_reason(payload) {
        lines.push(format!("  - {reason}: {count}"));
    }

    let candidate_display_limit = 10;
    let candidate_lines = artifact_candidate_lines(payload, candidate_display_limit);
    if !candidate_lines.is_empty() {
        lines.push(format!(
            "Rebuildable artifacts (showing {} of {candidate_count}):",
            candidate_lines.len()
        ));
        lines.extend(candidate_lines);
        if candidate_count > candidate_display_limit as u64 {
            lines.push(format!(
                "Use --verbose for the full candidate list from the inspected page, or --sort size --limit {candidate_display_limit} for a bounded largest-first review."
            ));
        }
    }

    let rehydrate_commands = rehydrate_command_lines(payload);
    if !rehydrate_commands.is_empty() {
        lines.push("Rehydrate removed dependencies with:".to_string());
        lines.extend(
            rehydrate_commands
                .into_iter()
                .map(|command| format!("  - {command}")),
        );
    }

    if let Some(next) = payload.get("next_command").and_then(Value::as_str) {
        lines.push(format!("Next safe command: {next}"));
    } else if scan_complete && remaining_count == 0 {
        lines.push("Cleanup complete: no eligible candidates remain.".to_string());
    } else {
        lines.push("Cleanup incomplete; eligible artifacts may remain.".to_string());
    }
    lines.push(String::new());

    Some(lines.join("\n"))
}

pub(crate) fn render_cleanup_summary(payload: &Value) -> Option<String> {
    render_artifact_cleanup_summary(payload)
}

fn artifact_candidate_lines(payload: &Value, limit: usize) -> Vec<String> {
    payload
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(limit)
        .filter_map(|row| {
            let path = row.get("path").and_then(Value::as_str)?;
            if row.get("usage_measurement").and_then(Value::as_str) == Some("not_measured_pressure")
            {
                return Some(format!("  - size not measured (pressure) {path}"));
            }
            let bytes = row.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
            Some(format!("  - {} {}", format_bytes(bytes), path))
        })
        .collect()
}

/// Allocated-byte totals are optional in the payload so an older cached report
/// still renders; a missing total reads as zero rather than hiding the line.
fn allocated_total(payload: &Value, field: &str) -> u64 {
    payload.get(field).and_then(Value::as_u64).unwrap_or(0)
}

/// Deduplicated rehydration guidance across every inspected checkout. Operators
/// need the set of commands that restores what cleanup removed, not one line
/// per removed path.
fn rehydrate_command_lines(payload: &Value) -> Vec<String> {
    let mut commands: Vec<String> = Vec::new();
    for command in payload
        .get("worktrees")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|worktree| worktree.get("rehydrate_commands").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
    {
        if !commands.iter().any(|existing| existing == command) {
            commands.push(command.to_string());
        }
    }
    commands
}

fn skipped_counts_by_reason(payload: &Value) -> Vec<(String, u64)> {
    if let Some(counts) = payload.get("skipped_counts_by_reason") {
        if let Ok(counts) = serde_json::from_value(counts.clone()) {
            return counts;
        }
    }
    let mut counts = std::collections::BTreeMap::new();
    if let Some(skipped) = payload.get("skipped").and_then(Value::as_array) {
        for row in skipped {
            if let Some(reason) = row.get("reason").and_then(Value::as_str) {
                *counts.entry(reason.to_string()).or_insert(0) += 1;
            }
        }
    }
    counts.into_iter().collect()
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;

    match bytes {
        0..=1023 => format!("{bytes} B"),
        _ if (bytes as f64) < MIB => format!("{:.1} KiB", bytes as f64 / KIB),
        _ if (bytes as f64) < GIB => format!("{:.1} MiB", bytes as f64 / MIB),
        _ => format!("{:.1} GiB", bytes as f64 / GIB),
    }
}

#[cfg(test)]
mod count_unit_tests {
    use super::*;

    fn category(name: &'static str, candidates: usize, applied: usize) -> CleanupInventoryCategory {
        category_in_mode(name, true, candidates, applied)
    }

    fn category_in_mode(
        name: &'static str,
        apply: bool,
        candidates: usize,
        applied: usize,
    ) -> CleanupInventoryCategory {
        category_from_command(
            CleanupCategoryCommands {
                category: name,
                apply,
                canonical_cleanup_command: format!("homeboy cleanup --include {name} --apply"),
                specialist_command: format!("homeboy {name} --apply"),
            },
            CleanupCategoryMetrics {
                candidate_count: candidates,
                applied_count: applied,
                skipped_count: 0,
                estimated_bytes: 0,
                reclaimed_bytes: 0,
            },
            serde_json::json!({}),
        )
        .expect("category fixture")
    }

    /// An apply that named candidates and removed none of them is reported
    /// distinctly, so `succeeded` never covers for a sweep that did nothing.
    /// It is a reporting distinction, never a failure or a continuation.
    ///
    /// An operator at 95% disk ran `--apply` expecting the advertised 143 MB,
    /// got zero bytes, and had no signal that anything was unusual (#14222).
    #[test]
    fn only_an_apply_that_reclaims_none_of_its_candidates_is_no_effect() {
        for (apply, candidates, applied, outcome) in [
            (true, 1, 0, "no_effect"),
            (true, 1, 1, "completed"),
            // Nothing to do is a genuine clean pass, not a no-effect apply.
            (true, 0, 0, "completed"),
            // A dry run applies nothing by definition.
            (false, 3, 0, "completed"),
        ] {
            let case = format!("apply={apply} candidates={candidates} applied={applied}");
            let row = category_in_mode("controller-scratch", apply, candidates, applied);
            assert_eq!(row.outcome, outcome, "{case}");
            assert!(row.failure.is_none(), "{case}");
            assert!(!is_bounded_continuation(&row), "{case}");
        }
    }

    /// A nonzero inventory exit names its cause at the top level instead of
    /// leaving it nested in one category (#17394).
    #[test]
    fn inventory_failure_lifts_the_first_failed_category_cause() {
        let mut failed = category("repo_artifacts", 0, 0);
        failed.failure = Some(CleanupInventoryCategoryFailure {
            code: "cleanup.partial_inventory".to_string(),
            message: "1 owned cleanup root(s) could not be inspected".to_string(),
            retryable: Some(true),
        });
        let failure = cleanup_inventory_failure(&[category("other", 0, 0), failed], 1, 0)
            .expect("failure is lifted");
        assert_eq!(failure.code, "cleanup.partial_inventory");
        assert_eq!(
            failure.message,
            "1 cleanup category failed; first: repo_artifacts: 1 owned cleanup root(s) could not be inspected"
        );
        assert_eq!(failure.retryable, Some(true));

        let contract = cleanup_inventory_failure(&[category("other", 0, 0)], 0, 2)
            .expect("unsatisfied contracts are named");
        assert_eq!(contract.code, "cleanup.native_contract_unsatisfied");
        assert!(cleanup_inventory_failure(&[category("other", 0, 0)], 0, 0).is_none());
    }

    /// Applied categories are counted as categories, however many resources
    /// each one removed: a sweep of 588 downloads is one category (#9483).
    #[test]
    fn category_success_is_counted_in_categories_not_resources() {
        let categories = vec![
            category("runner-downloads", 588, 588),
            category("runtime-temp", 12, 12),
            category("terminal-runs", 4, 0),
        ];

        assert_eq!(
            applied_category_count(&categories),
            2,
            "terminal-runs removed nothing, so only two categories executed"
        );
    }

    /// A database-backed category skipped because the store will not open must
    /// carry the store's own error code out to the envelope. Collapsing it into
    /// an undifferentiated failure is what left #10603 unreadable. A full disk
    /// is not retryable until capacity is reclaimed, and its remedy names the
    /// categories that still run; a corrupt database is not a capacity story.
    #[test]
    fn a_category_skipped_for_a_store_fault_names_its_code_and_whether_to_retry() {
        use homeboy::core::Error;

        for (error, code, retryable) in [
            (
                Error::storage_exhausted("No space left on device (os error 28)", None),
                "storage.exhausted",
                false,
            ),
            (
                Error::internal_unexpected(
                    "SQLite observation store error: open: disk image is malformed",
                ),
                "internal.unexpected",
                true,
            ),
        ] {
            let store = cleanup::StoreAvailability::from_open_error(&error);
            let reason = store.skip_reason().expect("degraded skip reason");

            let category = store_unavailable_category(TERMINAL_RUNS_METADATA, true, &store, reason);

            assert!(category.skipped, "{code}");
            let failure = category.failure.expect("failure");
            assert_eq!(failure.code, code);
            assert_eq!(failure.retryable, Some(retryable), "{code}");
            if code == "storage.exhausted" {
                assert!(category
                    .skip_reason
                    .expect("skip reason")
                    .contains("orphaned-artifact-bytes"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use homeboy::core::api_jobs::JobEventKind;
    use homeboy::core::test_support::{with_isolated_home, ControllerJobHarness};
    use homeboy::core::worktree;
    use homeboy::runner::runners::{RunnerActiveJobState, RunnerSessionState, RunnerStatusReport};
    use serde_json::json;
    use std::process::Command;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn cleanup_apply_respects_executor_evidence_ttl_and_run_status() {
        use homeboy::core::observation::{ObservationStore, RunStatus};

        homeboy::test_support::with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("observation store");
            let start_run = || {
                store
                    .start_run(
                        homeboy::core::observation::NewRunRecordBuilder::new("agent-task").build(),
                    )
                    .expect("start run")
            };
            let expired = start_run();
            let fresh = start_run();
            let active = start_run();
            for run in [&expired, &fresh] {
                store
                    .finish_run(&run.id, RunStatus::Pass, None)
                    .expect("finish run");
            }
            let evidence_root = homeboy::core::artifacts::root()
                .expect("artifact root")
                .join("agent-task/executor-evidence");
            let payload = b"{\"result\":\"pass\"}";
            let evidence = |run_id: &str, days_old: u64| {
                let dir = evidence_root.join(run_id);
                std::fs::create_dir_all(dir.join("task")).expect("create evidence directory");
                std::fs::write(dir.join("task/executor-result.json"), payload)
                    .expect("write evidence");
                std::fs::File::open(&dir)
                    .expect("open evidence directory")
                    .set_modified(SystemTime::now() - Duration::from_secs(days_old * 86_400))
                    .expect("age evidence directory");
                dir
            };
            let expired = evidence(&expired.id, 31);
            let orphaned = evidence("orphaned-run", 31);
            let active = evidence(&active.id, 31);
            let fresh = evidence(&fresh.id, 29);

            for apply in [false, true] {
                let result = cleanup_inventory(CleanupArgs {
                    apply,
                    include: vec![CleanupCategoryArg::PersistedRunArtifacts],
                    exclude: Vec::new(),
                    include_untagged: false,
                    older_than_days: None,
                    runtime_tmp_managed_older_than_days: None,
                    limit: None,
                    full: false,
                    cursor: None,
                    command: None,
                })
                .expect("cleanup inventory");
                assert_eq!(result.exit_code, 0, "{:#}", result.output);
                let category = &result.output["categories"][0];
                assert_eq!(category["category"], "persisted_run_artifacts");
                assert_eq!(category["candidate_count"], 2, "{category:#}");
                assert_eq!(
                    category["applied_count"],
                    if apply { 2 } else { 0 },
                    "{category:#}"
                );
                let estimated_bytes = 2 * payload.len() as u64;
                let reclaimed_bytes = if apply { estimated_bytes } else { 0 };
                assert_eq!(category["estimated_bytes"], estimated_bytes);
                assert_eq!(category["reclaimed_bytes"], reclaimed_bytes);
                assert_eq!(result.output["reclaimed_bytes"], reclaimed_bytes);
                // The resource lifecycle report carries a summary, not the full index.
                let lifecycle = &category["output"]["resource_lifecycle"];
                assert_eq!(lifecycle["resource_count"], 4);
                assert_eq!(lifecycle["estimated_bytes"], estimated_bytes);
                assert_eq!(lifecycle["reclaimed_bytes"], reclaimed_bytes);
                assert!(!lifecycle
                    .as_object()
                    .expect("resource lifecycle")
                    .values()
                    .any(Value::is_array));
                assert_eq!(expired.exists(), !apply);
                assert_eq!(orphaned.exists(), !apply);
                assert!(active.join("task/executor-result.json").is_file());
                assert!(fresh.join("task/executor-result.json").is_file());
            }
        });
    }

    #[test]
    fn persisted_run_artifacts_category_leaves_run_rows_to_terminal_runs() {
        use homeboy::core::observation::{NewRunRecordBuilder, ObservationStore, RunStatus};

        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("observation store");
            let run = store
                .start_run(NewRunRecordBuilder::new("test").build())
                .expect("start run");
            let root = store.artifact_root().expect("artifact root");
            let artifact_path = root.join("report.txt");
            std::fs::create_dir_all(&root).expect("create artifact root");
            std::fs::write(&artifact_path, "report").expect("write artifact");
            let artifact = store
                .record_artifact(&run.id, "report", &artifact_path)
                .expect("record artifact");
            let artifact_path = root.join(&artifact.path);

            store
                .update_run_metadata(
                    &run.id,
                    json!({"gate_feedback_baseline": {"current_diff": "x".repeat(32 * 1024)}}),
                )
                .expect("write metadata payload");
            let mut payloads = std::fs::read_dir(root.join("metadata-payloads"))
                .expect("metadata payload directory");
            let payload = payloads.next().expect("one payload").unwrap().path();
            assert!(payloads.next().is_none());
            let payload_bytes = std::fs::metadata(&payload).unwrap().len();
            store
                .update_run_metadata(&run.id, json!({}))
                .expect("drop payload reference");
            store
                .finish_run(&run.id, RunStatus::Pass, None)
                .expect("finish run");
            rusqlite::Connection::open(store.status().unwrap().path)
                .unwrap()
                .execute(
                    "UPDATE runs SET finished_at = '2000-01-01T00:00:00Z' WHERE id = ?1",
                    [&run.id],
                )
                .expect("age terminal run");

            let cleanup = |category| {
                let result = cleanup_inventory(CleanupArgs {
                    apply: true,
                    include: vec![category],
                    exclude: Vec::new(),
                    include_untagged: false,
                    older_than_days: None,
                    runtime_tmp_managed_older_than_days: None,
                    limit: None,
                    full: false,
                    cursor: None,
                    command: None,
                })
                .expect("cleanup inventory");
                assert_eq!(result.exit_code, 0, "{:#}", result.output);
                result.output
            };

            let output = cleanup(CleanupCategoryArg::PersistedRunArtifacts);
            assert!(!payload.exists());
            assert!(artifact_path.is_file());
            assert!(store.get_run(&run.id).unwrap().is_some());
            assert_eq!(store.list_artifacts(&run.id).unwrap()[0].id, artifact.id);
            let category = &output["categories"][0];
            assert_eq!(category["candidate_count"], 1);
            assert_eq!(category["applied_count"], 1);
            assert_eq!(category["estimated_bytes"], payload_bytes);
            assert_eq!(category["reclaimed_bytes"], payload_bytes);
            assert!(category["output"].get("persisted_artifacts").is_none());

            cleanup(CleanupCategoryArg::TerminalRuns);
            assert!(!artifact_path.exists());
            assert!(store.get_run(&run.id).unwrap().is_none());
            assert!(store.list_artifacts(&run.id).unwrap().is_empty());
        });
    }

    /// A runtime-tmp pass that stopped with inventory left must say so. The
    /// live dry run reported `has_more: true` with a `next_cursor`, yet the
    /// category claimed `outcome: completed` / `inventory_completeness:
    /// complete`, so the aggregate read as a clean zero-candidate sweep over a
    /// 290 GB backlog.
    #[test]
    fn runtime_tmp_category_with_remaining_inventory_is_partial_and_resumable() {
        homeboy::test_support::with_isolated_home(|root| {
            let runtime_root = root.path().join("runtime-tmp-backlog");
            std::fs::create_dir_all(&runtime_root).expect("runtime root");
            let stale = SystemTime::now() - Duration::from_secs(30 * 86_400);
            for index in 0..3 {
                let path = runtime_root.join(format!("homeboy-stray-{index}"));
                let file = std::fs::File::create(&path).expect("stray entry");
                file.set_modified(stale).expect("age stray entry");
            }
            let previous = std::env::var_os("HOMEBOY_RUNTIME_TMPDIR");
            std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", &runtime_root);

            let result = cleanup_inventory_with_deadline(
                CleanupArgs {
                    apply: false,
                    include: vec![CleanupCategoryArg::RuntimeTmp],
                    exclude: Vec::new(),
                    include_untagged: false,
                    older_than_days: None,
                    runtime_tmp_managed_older_than_days: None,
                    limit: Some(1),
                    full: false,
                    cursor: None,
                    command: None,
                },
                None,
            );

            match previous {
                Some(value) => std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", value),
                None => std::env::remove_var("HOMEBOY_RUNTIME_TMPDIR"),
            }

            let result = result.expect("aggregate result");
            let store = homeboy::core::observation::ObservationStore::open_initialized().unwrap();
            let runs = store.list_runs(Default::default()).unwrap();
            let run = runs.iter().find(|run| run.kind == "cleanup").unwrap();
            let spans = store.phase_spans(&run.id).unwrap().spans;
            let span = spans
                .iter()
                .find(|span| span.id == "cleanup.runtime_tmp")
                .unwrap();
            assert_eq!(
                span.status,
                homeboy_engine_primitives::phase_timing::PhaseStatus::Ok
            );
            assert!(span.duration_ms.is_some());
            let category = &result.output["categories"][0];
            assert_eq!(category["category"], "runtime_tmp");
            assert_eq!(category["output"]["has_more"], true);
            assert_eq!(category["candidate_count"], 1);
            assert_eq!(
                category["inventory_completeness"], "partial",
                "a pass that stopped with inventory left is not complete: {category}"
            );
            let cursor = category["output"]["next_cursor"]
                .as_str()
                .expect("next cursor");
            assert!(
                category["continuation_command"]
                    .as_str()
                    .is_some_and(|command| command.contains("--include runtime-tmp")
                        && command.contains(&posix_quote_arg(cursor))),
                "continuation must resume the runtime-tmp cursor: {category}"
            );
            assert_eq!(result.output["continuation_required"], true);
        });
    }

    #[test]
    fn terminal_run_cleanup_projects_a_page_continuation() {
        with_isolated_home(|_| {
            let store = homeboy::core::observation::ObservationStore::open_initialized().unwrap();
            for _ in 0..2 {
                let run = store
                    .start_run(
                        homeboy::core::observation::NewRunRecordBuilder::new("fixture").build(),
                    )
                    .unwrap();
                store
                    .finish_run(&run.id, homeboy::core::observation::RunStatus::Fail, None)
                    .unwrap();
            }
            let args = |cursor| CleanupArgs {
                apply: true,
                include: vec![CleanupCategoryArg::TerminalRuns],
                exclude: Vec::new(),
                include_untagged: false,
                older_than_days: Some(0),
                runtime_tmp_managed_older_than_days: None,
                limit: Some(1),
                full: false,
                cursor,
                command: None,
            };
            let result = cleanup_inventory_with_deadline(args(None), None).unwrap();
            let category = &result.output["categories"][0];
            assert_eq!(result.output["continuation_required"], true);
            assert_eq!(category["inventory_completeness"], "partial");
            assert_eq!(category["applied_count"], 1);
            assert_eq!(category["reclaimed_bytes"], 0);
            let cursor = category["output"]["next_cursor"].as_str().unwrap();
            assert_eq!(
                category["continuation_command"],
                format!(
                    "homeboy --placement local cleanup --include terminal-runs --apply --cursor {}",
                    posix_quote_arg(cursor)
                )
            );
            let next =
                cleanup_inventory_with_deadline(args(Some(cursor.to_owned())), None).unwrap();
            assert_eq!(next.output["continuation_required"], false);
            assert_eq!(next.output["categories"][0]["applied_count"], 1);
        });
    }

    #[test]
    fn scoped_cleanup_continuations_receive_the_aggregate_budget() {
        with_isolated_home(|_| {
            let retention = defaults::RetentionConfig::default();

            assert_eq!(
                cleanup_category_budget(false),
                Duration::from_secs(retention.cleanup_category_max_seconds)
            );
            assert_eq!(
                cleanup_category_budget(true),
                Duration::from_secs(
                    retention
                        .cleanup_category_max_seconds
                        .max(retention.cleanup_aggregate_max_seconds)
                )
            );
        });
    }

    fn controller_cleanup_request() -> Value {
        serde_json::to_value(CleanupArgs {
            apply: true,
            include: vec![CleanupCategoryArg::ControllerScratch],
            exclude: Vec::new(),
            include_untagged: false,
            older_than_days: None,
            runtime_tmp_managed_older_than_days: None,
            limit: None,
            full: false,
            cursor: None,
            command: None,
        })
        .expect("serialize cleanup request")
    }

    #[test]
    fn execute_and_resume_use_the_controller_job_handle_boundary() {
        with_isolated_home(|_| {
            let request = controller_cleanup_request();
            let driver: Arc<dyn ControllerJobDriver> = Arc::new(CleanupJobDriver);
            let harness = ControllerJobHarness::new(Arc::clone(&driver), request.clone())
                .expect("construct controller job harness");

            let result = driver
                .execute(request.clone(), harness.handle())
                .expect("execute isolated cleanup");
            assert_eq!(result["phase"], "completed");
            let checkpoint = harness
                .checkpoint()
                .expect("read checkpoint")
                .expect("completed cleanup checkpoint");
            assert_eq!(checkpoint["completed"]["phase"], "completed");
            assert!(harness
                .events()
                .expect("read controller events")
                .into_iter()
                .any(|event| event.kind == JobEventKind::Progress
                    && event.data.as_ref().and_then(|data| data.get("phase"))
                        == Some(&json!("running"))));

            let first = driver
                .resume(checkpoint.clone(), harness.handle())
                .expect("first completed replay");
            let second = driver
                .resume(checkpoint, harness.handle())
                .expect("second completed replay");
            assert_eq!(first, second);
            assert_eq!(first, result);

            let cancelled = ControllerJobHarness::new(Arc::clone(&driver), request.clone())
                .expect("construct cancelled controller job harness");
            cancelled
                .request_cancellation("test cancellation")
                .expect("request cancellation");
            assert_eq!(
                driver
                    .execute(request, cancelled.handle())
                    .expect("cancel before cleanup starts"),
                json!({ "phase": "cancelled" })
            );
        });
    }

    #[test]
    fn runtime_temp_retained_records_expose_producer_run_and_unknown_boundaries() {
        let managed = runtime_tmp_retained_record(engine::temp::RuntimeTempCleanupRow {
            path: "/tmp/managed".to_string(),
            name: "managed".to_string(),
            action: "skip".to_string(),
            reason: "runtime temp pin owner PID 1 is running".to_string(),
            size_bytes: 42,
            allocated_bytes: 42,
            verified_reclaimed_bytes: 0,
            owner_id: Some("owner-1".to_string()),
            owner_pid: Some(1),
            owner_state: Some("active".to_string()),
            producer: Some("runner_execution".to_string()),
            run_id: Some("run-1".to_string()),
            age_seconds: Some(1),
            protection_reason: Some("runtime temp pin owner PID 1 is running".to_string()),
        });
        assert_eq!(managed.owner, "runner_execution (owner-1)");
        assert_eq!(managed.run_id.as_deref(), Some("run-1"));
        assert_eq!(managed.liveness, "active");
        assert!(managed
            .reason
            .contains("homeboy cleanup --include runtime-tmp"));

        let unknown = runtime_tmp_retained_record(engine::temp::RuntimeTempCleanupRow {
            path: "/tmp/external".to_string(),
            name: "external".to_string(),
            action: "skip".to_string(),
            reason: "entry is newer than retention cutoff".to_string(),
            size_bytes: 11,
            allocated_bytes: 11,
            verified_reclaimed_bytes: 0,
            owner_id: None,
            owner_pid: None,
            owner_state: None,
            producer: None,
            run_id: None,
            age_seconds: None,
            protection_reason: None,
        });
        assert_eq!(unknown.owner, "external/unattributed");
        assert_eq!(unknown.liveness, "external_unknown");
    }

    #[test]
    fn retained_storage_aggregation_is_bounded_and_groups_lifecycle_dimensions() {
        let records = vec![
            RetainedStorageRecord {
                category: "controller_scratch".to_string(),
                reason: "referenced by recoverable run".to_string(),
                owner: "runtime-a".to_string(),
                run_id: Some("run-1".to_string()),
                liveness: "lifecycle_pinned".to_string(),
                age: "under_1d".to_string(),
                age_seconds: Some(7_200),
                size_bytes: 30,
                reference: "runtime-a".to_string(),
            },
            RetainedStorageRecord {
                category: "shared_cargo_targets".to_string(),
                reason: "active lease".to_string(),
                owner: "cook-1".to_string(),
                run_id: None,
                liveness: "active".to_string(),
                age: "unknown".to_string(),
                age_seconds: None,
                size_bytes: 50,
                reference: "target-a".to_string(),
            },
            RetainedStorageRecord {
                category: "shared_cargo_targets".to_string(),
                reason: "within age and size budget".to_string(),
                owner: "cook-2".to_string(),
                run_id: None,
                liveness: "unknown".to_string(),
                age: "under_7d".to_string(),
                age_seconds: Some(172_800),
                size_bytes: 20,
                reference: "target-b".to_string(),
            },
        ];
        let report = build_retained_storage_report(
            records,
            2,
            None,
            RetainedStorageSqlite {
                path: "homeboy.sqlite".to_string(),
                exists: true,
                size_bytes: 10,
                compaction: "delegated",
            },
            test_filesystem(),
        );

        assert_eq!(report.retained_count, 3);
        assert_eq!(report.retained_bytes, 100);
        assert_eq!(report.largest_examples.len(), 2);
        assert_eq!(report.largest_examples[0].reference, "target-a");
        assert_eq!(
            report.continuation.as_deref(),
            Some("homeboy cleanup retained-storage --limit 2 --cursor runtime-a")
        );
        assert!(report
            .by_category
            .iter()
            .any(|row| row.key == "shared_cargo_targets"
                && row.count == 2
                && row.size_bytes == 70));
        assert_eq!(report.by_owner[0].key, "cook-1");
        assert_eq!(report.by_owner[1].count, 2);
        assert_eq!(report.by_owner[1].size_bytes, 50);
        assert!(report
            .by_liveness
            .iter()
            .any(|row| row.key == "active" && row.size_bytes == 50));
        assert_eq!(report.by_age[1].key, "other");
        assert_eq!(report.by_age[1].size_bytes, 50);
        let continuation = build_retained_storage_report(
            report.largest_examples.clone(),
            1,
            Some("target-a"),
            RetainedStorageSqlite {
                path: "homeboy.sqlite".to_string(),
                exists: true,
                size_bytes: 10,
                compaction: "delegated",
            },
            test_filesystem(),
        );
        assert_eq!(continuation.largest_examples[0].reference, "runtime-a");
        assert_eq!(age_bucket(3_600), "under_1d");
        // No existing producer emits `reclaimable`, so the split is inert until
        // an artifact-root producer contributes.
        assert_eq!(report.reclaimable_count, 0);
        assert_eq!(report.reclaimable_bytes, 0);
    }

    #[test]
    fn retained_storage_bounds_high_cardinality_json_without_losing_totals() {
        const TOTAL: usize = 5_030;
        let records: Vec<_> = (0..TOTAL)
            .map(|index| {
                let mut record = retained_record("scratch", "active", index as u64 + 1);
                record.reference = format!("resource-{index}");
                record.run_id = Some(format!("run-{index}"));
                record.reason = format!("reason-{index}");
                record
            })
            .collect();
        let bytes = records.iter().map(|row| row.size_bytes).sum::<u64>();
        let root = tempfile::tempdir().unwrap();
        for index in 0..12 {
            let path = root.path().join(format!("store-{index}"));
            std::fs::create_dir(&path).unwrap();
            for child in 0..12 {
                std::fs::write(path.join(format!("file-{child}")), b"bytes").unwrap();
            }
        }
        let filesystem = || {
            retained_storage_filesystem_inventory_for(
                root.path().to_path_buf(),
                root.path().to_path_buf(),
                root.path().join("artifacts"),
                root.path().join("cargo-targets"),
            )
            .unwrap()
        };
        let report =
            build_retained_storage_report(records.clone(), 10, None, test_sqlite(), filesystem());
        let json = serde_json::to_vec_pretty(&report).unwrap();
        assert!(json.len() < 32 * 1024);
        let parsed: Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(parsed["inspected_count"], TOTAL);
        assert_eq!(parsed["retained_bytes"], bytes);
        for rows in [
            &report.by_owner,
            &report.by_reason,
            &report.by_category,
            &report.by_liveness,
            &report.by_age,
        ] {
            assert!(rows.len() <= 10);
            assert_eq!(rows.iter().map(|row| row.count).sum::<usize>(), TOTAL);
            assert_eq!(rows.iter().map(|row| row.size_bytes).sum::<u64>(), bytes);
        }
        assert_eq!(report.by_owner[0].size_bytes, TOTAL as u64);
        let other = report.by_owner.last().unwrap();
        assert_eq!(other.key, "other");
        assert_eq!(other.omitted_keys, Some(TOTAL - 9));
        assert_eq!(report.largest_examples.len(), 10);
        assert_eq!(report.filesystem.top_level.len(), 10);
        assert_eq!(report.filesystem.omitted_top_level_count, 2);
        assert!(report
            .filesystem
            .top_level
            .iter()
            .all(|entry| entry.largest_examples.len() == 1 && entry.omitted_example_count == 11));
        let next = build_retained_storage_report(
            records.clone(),
            1,
            Some(&report.largest_examples[9].reference),
            test_sqlite(),
            filesystem(),
        );
        assert_eq!(next.largest_examples[0].size_bytes, TOTAL as u64 - 10);
        assert_eq!(next.by_owner[0].omitted_keys, Some(TOTAL));
        let full =
            build_retained_storage_report(records, usize::MAX, None, test_sqlite(), filesystem());
        assert_eq!(full.largest_examples.len(), TOTAL);
        assert_eq!(full.by_owner.len(), TOTAL);
        assert_eq!(full.filesystem.top_level.len(), 12);
        assert_eq!(
            full.filesystem.reconciliation.top_level_apparent_bytes,
            report.filesystem.reconciliation.top_level_apparent_bytes
        );
    }

    #[test]
    fn explicit_cleanup_evidence_is_not_limited_by_child_pipe_capture() {
        let payload = serde_json::json!({"data": "x".repeat(CLEANUP_CATEGORY_OUTPUT_LIMIT + 1)});
        let mut process = Command::new("unused");
        let spool = spool_full_cleanup_evidence(&mut process, true)
            .unwrap()
            .unwrap();
        serde_json::to_writer(&spool, &payload).unwrap();
        assert_eq!(
            parse_cleanup_child_evidence(Some(spool), b"").unwrap(),
            payload
        );
    }

    #[test]
    fn cleanup_detail_budget_limits_nested_rows() {
        let mut output =
            serde_json::json!({"owners": [{"resources": [1,2,3]}, {"resources": [4,5,6]}, {}]});
        bound_category_evidence(
            &mut output,
            cleanup_detail_budget(Some(2)),
            "continue",
            "export",
        );
        assert_eq!(output["owners"].as_array().unwrap().len(), 2);
        assert_eq!(output["owners_truncation"]["omitted_items"], 1);
        assert_eq!(output["owners"][0]["resources"], serde_json::json!([1, 2]));
        assert_eq!(
            output["owners"][0]["resources_truncation"]["total_items"],
            3
        );
    }

    fn retained_record(category: &str, liveness: &str, size_bytes: u64) -> RetainedStorageRecord {
        RetainedStorageRecord {
            category: category.to_string(),
            reason: "test".to_string(),
            owner: "homeboy".to_string(),
            run_id: None,
            liveness: liveness.to_string(),
            age: "unknown".to_string(),
            age_seconds: None,
            size_bytes,
            reference: format!("{category}/{liveness}"),
        }
    }

    fn test_sqlite() -> RetainedStorageSqlite {
        RetainedStorageSqlite {
            path: "homeboy.sqlite".to_string(),
            exists: true,
            size_bytes: 10,
            compaction: "delegated",
        }
    }

    fn test_filesystem() -> RetainedStorageFilesystem {
        RetainedStorageFilesystem {
            inventory_completeness: "complete",
            actionable_next_step: None,
            root: RetainedStorageFilesystemUsage {
                path: "/homeboy".to_string(),
                exists: true,
                apparent_bytes: 0,
                physical_bytes: 0,
            },
            config_root: RetainedStorageFilesystemUsage {
                path: "/homeboy-config".to_string(),
                exists: true,
                apparent_bytes: 0,
                physical_bytes: 0,
            },
            top_level: Vec::new(),
            omitted_top_level_count: 0,
            reconciliation: RetainedStorageReconciliation {
                top_level_apparent_bytes: 0,
                top_level_physical_bytes: 0,
                apparent_difference_bytes: 0,
                physical_difference_bytes: 0,
                apparent_difference_direction: "equal",
                physical_difference_direction: "equal",
            },
            accounting_notes: Vec::new(),
        }
    }

    #[test]
    fn filesystem_usage_bounds_high_volume_inventory_and_preserves_partial_bytes() {
        let root = TempDir::new().expect("high-volume storage root");
        for index in 0..=RETAINED_STORAGE_FILESYSTEM_ENTRY_BUDGET {
            std::fs::write(
                root.path().join(format!("entry-{index:05}")),
                b"useful-bytes",
            )
            .expect("create inventory entry");
        }

        let usage = filesystem_usage(root.path()).expect("bounded filesystem usage");
        assert!(usage.truncated, "entry budget must mark incomplete totals");
        assert!(
            usage.apparent_bytes > 0,
            "measured partial bytes are retained"
        );

        let mut budget = FilesystemScanBudget::default();
        let first = filesystem_usage_with_budget(root.path(), &mut budget)
            .expect("first shared-budget walk");
        let visited_after_first = budget.visited;
        let second = filesystem_usage_with_budget(root.path(), &mut budget)
            .expect("second shared-budget walk");
        assert!(first.apparent_bytes > 0);
        assert!(second.truncated);
        assert_eq!(budget.visited, visited_after_first);
        assert!(budget.visited <= RETAINED_STORAGE_FILESYSTEM_ENTRY_BUDGET);

        let filesystem = retained_storage_filesystem_inventory_for(
            root.path().to_path_buf(),
            root.path().join("config"),
            root.path().join("artifacts"),
            root.path().join("cargo-targets"),
        )
        .expect("bounded filesystem report");
        assert_eq!(filesystem.inventory_completeness, "partial");
        assert!(filesystem.actionable_next_step.is_some());
        let evidence = serde_json::to_value(filesystem).expect("serialize filesystem report");
        assert!(evidence.get("continuation").is_none());
        assert!(evidence.get("continuation_required").is_none());
    }

    #[test]
    fn filesystem_inventory_exposes_large_cargo_children_and_unknown_storage() {
        let root = TempDir::new().expect("storage root");
        let cargo = root.path().join(homeboy::core::paths::CARGO_TARGETS_STORE);
        let target = cargo.join("homeboy-b706ed1ffed4");
        std::fs::create_dir_all(&target).expect("cargo target");
        let debug = target.join("debug");
        std::fs::File::create(&debug)
            .expect("debug artifact")
            .set_len(42 * 1024 * 1024 * 1024)
            .expect("sparse 42 GiB debug artifact");
        let unknown = root.path().join("left-behind-store");
        std::fs::create_dir_all(&unknown).expect("unknown store");
        std::fs::write(unknown.join("data"), b"unmanaged").expect("unknown data");

        let cargo_entry = filesystem_entry(cargo).expect("cargo inventory");
        assert_eq!(cargo_entry.category, "shared_cargo_targets");
        assert_eq!(
            cargo_entry.cleanup_or_status_command,
            "homeboy cleanup --include shared-cargo-targets"
        );
        assert!(
            cargo_entry.largest_examples[0].apparent_bytes >= 42 * 1024 * 1024 * 1024,
            "the target directory includes its own metadata beside the debug file"
        );
        assert!(cargo_entry.largest_examples[0]
            .path
            .ends_with("homeboy-b706ed1ffed4"));

        let unknown_entry = filesystem_entry(unknown).expect("unknown inventory");
        assert_eq!(unknown_entry.category, "unknown_storage");
        assert_eq!(unknown_entry.classification, "unknown/unmanaged");
        assert_eq!(
            unknown_entry.cleanup_or_status_command,
            "inspect path ownership before removal"
        );
    }

    #[test]
    fn filesystem_inventory_separates_current_and_superseded_observation_stores() {
        let root = TempDir::new().expect("storage root");
        let category = |name: &str| {
            let path = root.path().join(name);
            std::fs::write(&path, b"sqlite").expect("store file");
            filesystem_entry(path).expect("store inventory").category
        };

        assert_eq!(
            category(homeboy::core::paths::OBSERVATION_DB_FILENAME),
            "sqlite_observation_store"
        );
        assert_eq!(category("homeboy.sqlite"), "superseded_observation_store");
        assert_eq!(
            category("homeboy-v28.sqlite"),
            "superseded_observation_store"
        );
        assert_eq!(category("homeboy-vx.sqlite"), "unknown_storage");
    }

    #[test]
    fn retained_storage_filesystem_inventory_reports_configured_external_cargo_root() {
        let data = TempDir::new().expect("data root");
        let config = TempDir::new().expect("config root");
        let cargo_root = TempDir::new().expect("cargo root");
        std::fs::write(cargo_root.path().join("artifact"), b"cargo output")
            .expect("cargo artifact");

        let inventory = retained_storage_filesystem_inventory_for(
            data.path().to_path_buf(),
            config.path().to_path_buf(),
            data.path().join("artifacts"),
            cargo_root.path().to_path_buf(),
        )
        .expect("filesystem inventory");

        let cargo = inventory
            .top_level
            .iter()
            .find(|entry| entry.category == "shared_cargo_targets")
            .expect("configured Cargo root");
        assert_eq!(cargo.path, cargo_root.path().display().to_string());
        assert_eq!(cargo.classification, "managed/external");
        assert_eq!(
            cargo.cleanup_or_status_command,
            "homeboy cleanup --include shared-cargo-targets"
        );
    }

    #[test]
    fn retained_storage_probes_the_config_volume_the_data_root_cannot_see() {
        // During the 2026-07-29 outage the config volume was full and this
        // report said the system was healthy, because `homeboy()` was never
        // probed. Every byte below lives on a root the data-root walk cannot
        // reach.
        let data = TempDir::new().expect("data root");
        let config = TempDir::new().expect("config root");
        let rig_logs = config.path().join("rigs").join("demo.state").join("logs");
        std::fs::create_dir_all(&rig_logs).expect("rig log dir");
        std::fs::write(rig_logs.join("runner.log"), vec![b'l'; 64 * 1024]).expect("rig log");
        std::fs::create_dir_all(config.path().join("backups")).expect("backups");
        std::fs::write(config.path().join("backups").join("homeboy.json"), b"{}")
            .expect("backup file");

        let inventory = retained_storage_filesystem_inventory_for(
            data.path().to_path_buf(),
            config.path().to_path_buf(),
            data.path().join("artifacts"),
            data.path().join("cargo-targets"),
        )
        .expect("filesystem inventory");

        assert!(inventory.config_root.exists);
        assert_eq!(
            inventory.config_root.path,
            config.path().display().to_string()
        );
        assert!(
            inventory.config_root.apparent_bytes >= 64 * 1024,
            "the config volume must be measured, not assumed empty"
        );

        let entry = inventory
            .top_level
            .iter()
            .find(|entry| entry.category == "config_root")
            .expect("config root is a probed top-level root");
        assert_eq!(entry.classification, "managed/external");
        assert_eq!(entry.cleanup_or_status_command, "homeboy cleanup");
        assert!(
            entry
                .largest_examples
                .iter()
                .any(|child| child.path.ends_with("rigs")),
            "the operator gets a drill-down into the volume that filled"
        );

        // `managed/external` roots are excluded from the data-root
        // reconciliation on purpose: they are not part of the walk those
        // totals balance against. The config volume is therefore reported
        // without corrupting the data-root balance.
        assert_eq!(inventory.reconciliation.top_level_apparent_bytes, 0);
        assert!(
            inventory.reconciliation.top_level_apparent_bytes
                < inventory.config_root.apparent_bytes
        );
    }

    #[test]
    fn a_config_root_sharing_a_subtree_with_the_data_root_is_never_listed_twice() {
        // `HOMEBOY_DATA_DIR` can legally be pointed at the config root. Sharing
        // a filesystem is not double-counting; sharing a subtree is.
        let root = TempDir::new().expect("shared root");
        std::fs::write(root.path().join("homeboy.json"), b"{}").expect("config file");

        let inventory = retained_storage_filesystem_inventory_for(
            root.path().to_path_buf(),
            root.path().to_path_buf(),
            root.path().join("artifacts"),
            root.path().join("cargo-targets"),
        )
        .expect("filesystem inventory");

        assert_eq!(
            inventory
                .top_level
                .iter()
                .filter(|entry| entry.category == "config_root")
                .count(),
            0,
            "a config root already covered by the data-root walk must not be re-added"
        );
        assert_eq!(inventory.config_root.path, inventory.root.path);
        assert!(inventory.config_root.exists);

        // The reverse nesting: a config root that contains the data root would
        // count the data root twice.
        let config = TempDir::new().expect("config root");
        let data = config.path().join("data");
        std::fs::create_dir_all(&data).expect("nested data root");
        let inventory = retained_storage_filesystem_inventory_for(
            data.clone(),
            config.path().to_path_buf(),
            data.join("artifacts"),
            data.join("cargo-targets"),
        )
        .expect("filesystem inventory");
        assert!(!inventory
            .top_level
            .iter()
            .any(|entry| entry.category == "config_root"));
    }

    #[cfg(unix)]
    #[test]
    fn filesystem_usage_deduplicates_hard_links_in_root_totals() {
        let root = TempDir::new().expect("storage root");
        let first = root.path().join("cargo-targets");
        let second = root.path().join("controller-scratch");
        std::fs::create_dir_all(&first).expect("first store");
        std::fs::create_dir_all(&second).expect("second store");
        let original = first.join("shared");
        std::fs::File::create(&original)
            .expect("shared file")
            .set_len(1024 * 1024)
            .expect("shared file length");
        std::fs::hard_link(&original, second.join("shared")).expect("hard link");

        let root_usage = filesystem_usage(root.path()).expect("root usage");
        let per_store_apparent = filesystem_usage(&first)
            .expect("first usage")
            .apparent_bytes
            + filesystem_usage(&second)
                .expect("second usage")
                .apparent_bytes;
        assert!(
            root_usage.apparent_bytes < per_store_apparent,
            "root accounting must count one shared inode once"
        );
    }

    #[test]
    fn reclaimable_storage_is_never_summed_into_the_retained_total() {
        // "cleanup cannot free this" and "cleanup has not freed this yet" are
        // different answers to "where did my disk go". Adding them together
        // would tell an operator their disk is unreclaimable when it is not.
        let report = build_retained_storage_report(
            vec![
                retained_record("shared_cargo_targets", "active", 100),
                retained_record("persisted_run_artifacts", LIVENESS_RECLAIMABLE, 900),
                retained_record("runner_downloads", LIVENESS_RECLAIMABLE, 50),
            ],
            10,
            None,
            test_sqlite(),
            test_filesystem(),
        );

        assert_eq!(report.inspected_count, 3);
        assert_eq!(report.retained_count, 1);
        assert_eq!(report.retained_bytes, 100);
        assert_eq!(report.reclaimable_count, 2);
        assert_eq!(report.reclaimable_bytes, 950);
        // Both remain visible in the dimensional aggregates, which cover every
        // inspected record.
        assert!(report
            .by_liveness
            .iter()
            .any(|row| row.key == LIVENESS_RECLAIMABLE && row.size_bytes == 950));
    }

    #[test]
    fn retained_storage_names_a_reclaim_command_for_every_artifact_root_category() {
        let report =
            build_retained_storage_report(Vec::new(), 1, None, test_sqlite(), test_filesystem());

        // The report used to accumulate from five sources and never reach the
        // artifact root, so an operator saw bytes it could not name a command
        // for (#10316). Controller scratch and Cargo targets keep their owning
        // commands too, so retained-storage never claims a store it does not own.
        for category in [
            "terminal-runs",
            "runner-downloads",
            "orphaned-artifact-bytes",
            "controller-scratch",
            "shared-cargo-targets",
        ] {
            assert!(
                report
                    .safe_next_commands
                    .iter()
                    .any(|command| command == &format!("homeboy cleanup --include {category}")),
                "missing reclaim command for {category}"
            );
        }
    }

    /// Every declared category is either swept unattended or held out with a
    /// written reason. The set was 7 of 13, and the four it omitted were not
    /// all deliberate: `remote-lab-workspaces` and `runner-binary-caches` were
    /// simply never added, on remote hosts nobody inspects (#11131). A
    /// partition test is what makes "forgotten" impossible to reach again --
    /// adding a fourteenth category without deciding its unattended status now
    /// fails here.
    #[test]
    fn every_cleanup_category_is_either_swept_unattended_or_held_out_with_a_reason() {
        use clap::ValueEnum;

        let mut decided: Vec<CleanupCategoryArg> = AUTOMATIC_RETENTION_CATEGORIES.to_vec();
        for (category, reason) in AUTOMATIC_RETENTION_OUT_OF_SCOPE {
            assert!(
                !reason.trim().is_empty(),
                "{category:?} must say why it is held out"
            );
            assert!(
                !decided.contains(&category),
                "{category:?} cannot be both swept and held out"
            );
            decided.push(category);
        }

        for category in CleanupCategoryArg::value_variants() {
            assert!(
                decided.contains(category),
                "{category:?} has no unattended-retention decision recorded"
            );
        }
        assert_eq!(decided.len(), CleanupCategoryArg::value_variants().len());
    }

    /// Unattended retention membership is a deliberate decision per category:
    /// remote categories nobody inspects (#11131), test homes whose owners were
    /// killed (#11073) and the release store (#14223) are swept; live runner
    /// inputs, operator worktrees and the separately budgeted Cargo pass are not.
    #[test]
    fn unattended_retention_membership_is_deliberate() {
        for (category, automatic) in [
            (CleanupCategoryArg::RemoteLabWorkspaces, true),
            (CleanupCategoryArg::RunnerBinaryCaches, true),
            (CleanupCategoryArg::LeakedTestHomes, true),
            (CleanupCategoryArg::ReleaseArtifacts, true),
            (CleanupCategoryArg::CookBaselines, true),
            (CleanupCategoryArg::RunnerDownloads, false),
            (CleanupCategoryArg::TaskWorktrees, false),
            (CleanupCategoryArg::SharedCargoTargets, false),
            (CleanupCategoryArg::CallerCargoTargets, false),
        ] {
            assert_eq!(
                AUTOMATIC_RETENTION_CATEGORIES.contains(&category),
                automatic,
                "{category:?}"
            );
        }
    }

    /// Every automatic category is bounded by the default policy before it is
    /// allowed to run unattended, and the aggregate shares the specialists'
    /// runner age floor and page limit.
    #[test]
    fn automatic_categories_are_bounded_by_the_default_policy() {
        let policy = cleanup::cleanup_policy_from_retention(
            &defaults::RetentionConfig::default(),
            CleanupPolicyOverrides::default(),
        )
        .expect("resolve policy");

        assert_eq!(policy.runner_min_age_hours, cleanup::RUNNER_MIN_AGE_HOURS);
        assert!(policy.runner_min_age_hours > 0);
        assert_eq!(
            policy.runner_workspace_page_limit,
            cleanup::RUNNER_WORKSPACE_PAGE_LIMIT
        );
        assert!(policy.runner_workspace_page_limit > 0);
        assert_eq!(
            CleanupPolicy::runner_workspace_passes(true),
            cleanup::RUNNER_WORKSPACE_APPLY_PASSES
        );
        assert!(policy.leaked_test_home_min_age() > Duration::ZERO);
        assert!(policy.leaked_test_home_max_total_bytes < u64::MAX);
        assert!(policy.release_artifact_max_count < usize::MAX);
        assert!(policy.release_artifact_max_bytes < u64::MAX);
        assert!(policy.release_artifact_min_age() > Duration::ZERO);
        assert!(policy.scan_limit() > 0);
    }

    #[test]
    fn cleanup_category_selection_is_table_driven() {
        let cases = [
            (vec![], vec![], CleanupCategoryArg::RepoArtifacts, true),
            (
                vec![CleanupCategoryArg::TaskWorktrees],
                vec![],
                CleanupCategoryArg::RepoArtifacts,
                false,
            ),
            (
                vec![CleanupCategoryArg::TaskWorktrees],
                vec![],
                CleanupCategoryArg::TaskWorktrees,
                true,
            ),
            (
                vec![],
                vec![CleanupCategoryArg::RuntimeTmp],
                CleanupCategoryArg::RuntimeTmp,
                false,
            ),
            // #10564: opt-in-only categories are absent from a bare sweep,
            // reachable by an explicit `--include`, and still suppressible by
            // `--exclude`.
            (vec![], vec![], CleanupCategoryArg::RunnerDownloads, false),
            (
                vec![CleanupCategoryArg::RunnerDownloads],
                vec![],
                CleanupCategoryArg::RunnerDownloads,
                true,
            ),
            (
                vec![CleanupCategoryArg::RunnerDownloads],
                vec![CleanupCategoryArg::RunnerDownloads],
                CleanupCategoryArg::RunnerDownloads,
                false,
            ),
            // Automatic categories stay excludable by an operator.
            (
                vec![],
                vec![CleanupCategoryArg::LeakedTestHomes],
                CleanupCategoryArg::LeakedTestHomes,
                false,
            ),
            (
                vec![],
                vec![CleanupCategoryArg::ReleaseArtifacts],
                CleanupCategoryArg::ReleaseArtifacts,
                false,
            ),
        ];

        for (include, exclude, category, expected) in cases {
            assert_eq!(
                CleanupCategorySelection::new(include, exclude).includes(category),
                expected
            );
        }
    }

    #[test]
    fn runtime_tmp_failure_does_not_prevent_later_independent_categories() {
        let mut categories = Vec::new();
        let mut executed = Vec::new();

        isolate_cleanup_category(
            &mut categories,
            RUNTIME_TMP_METADATA,
            true,
            CleanupCategoryCommandOverrides {
                canonical: Some("homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 3 --apply"),
                specialist: Some("homeboy self cleanup-runtime-tmp --runtime-tmp-managed-older-than-days 3 --apply"),
            },
            || unreachable!("not deferred"),
            || {
            executed.push("runtime_tmp");
            Err(homeboy::core::Error::internal_io(
                "Permission denied (os error 13)",
                Some("read runtime temp directory".to_string()),
            ))
            },
        );
        isolate_cleanup_category(
            &mut categories,
            CONTROLLER_SCRATCH_METADATA,
            true,
            CleanupCategoryCommandOverrides::default(),
            || unreachable!("not deferred"),
            || {
                executed.push("controller_scratch");
                category_from_output(
                    CONTROLLER_SCRATCH_METADATA,
                    true,
                    CleanupCategoryMetrics {
                        candidate_count: 1,
                        applied_count: 1,
                        skipped_count: 0,
                        estimated_bytes: 128,
                        reclaimed_bytes: 128,
                    },
                    serde_json::json!({ "reclaimed": "scratch" }),
                )
                .map(|category| vec![category])
            },
        );
        isolate_cleanup_category(
            &mut categories,
            CONTROLLER_SCRATCH_METADATA,
            true,
            CleanupCategoryCommandOverrides::default(),
            || unreachable!("not deferred"),
            || {
                executed.push("controller_scratch");
                category_from_output(
                    CONTROLLER_SCRATCH_METADATA,
                    true,
                    CleanupCategoryMetrics {
                        candidate_count: 1,
                        applied_count: 1,
                        skipped_count: 0,
                        estimated_bytes: 256,
                        reclaimed_bytes: 256,
                    },
                    serde_json::json!({ "reclaimed": "runtimes" }),
                )
                .map(|category| vec![category])
            },
        );

        assert_eq!(
            executed,
            ["runtime_tmp", "controller_scratch", "controller_scratch"]
        );
        assert_eq!(categories.len(), 3);
        assert_eq!(categories[0].category, "runtime_tmp");
        assert_eq!(
            categories[0]
                .failure
                .as_ref()
                .map(|failure| failure.code.as_str()),
            Some("internal.io_error")
        );
        assert_eq!(categories[1].reclaimed_bytes, 128);
        assert_eq!(categories[2].reclaimed_bytes, 256);
        assert_eq!(
            categories[0].canonical_cleanup_command,
            "homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 3 --apply"
        );

        let actionable = cleanup_actionable(&categories, true);
        assert_eq!(
            actionable
                .next_actions
                .iter()
                .find(|action| action.kind.is_some())
                .map(|action| action.command.as_str()),
            Some(
                "homeboy self cleanup-runtime-tmp --runtime-tmp-managed-older-than-days 3 --apply"
            )
        );
    }

    #[test]
    fn a_category_with_an_io_error_still_fails() {
        homeboy::test_support::with_isolated_home(|root| {
            let blocked_root = root.path().join("runtime-tmp-file");
            std::fs::write(&blocked_root, "not a directory").expect("runtime temp fixture");
            let previous = std::env::var_os("HOMEBOY_RUNTIME_TMPDIR");
            std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", &blocked_root);

            let result = run(
                CleanupArgs {
                    apply: true,
                    include: vec![
                        CleanupCategoryArg::RuntimeTmp,
                        CleanupCategoryArg::ControllerScratch,
                    ],
                    exclude: Vec::new(),
                    include_untagged: false,
                    older_than_days: None,
                    runtime_tmp_managed_older_than_days: Some(3),
                    limit: Some(10),
                    full: false,
                    cursor: None,
                    command: None,
                },
                homeboy::cli_surface::Placement::Local,
            );

            match previous {
                Some(value) => std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", value),
                None => std::env::remove_var("HOMEBOY_RUNTIME_TMPDIR"),
            }

            let (output, exit_code) = result.expect("aggregate result");
            assert_eq!(exit_code, 1);
            assert_eq!(output["status"], "partial_failure");
            assert_eq!(output["execution"]["placement"], "local");
            assert_eq!(output["execution"]["mode"], "synchronous");
            assert_eq!(output["execution"]["durable"], false);
            assert_eq!(output["failed_category_count"], 1);
            let categories = output["categories"].as_array().expect("categories");
            assert_eq!(categories.len(), 2);
            assert_eq!(categories[0]["category"], "runtime_tmp");
            assert_eq!(categories[0]["failure"]["code"], "internal.io_error");
            assert_eq!(
                categories[0]["canonical_cleanup_command"],
                "homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 3 --apply"
            );
            assert_eq!(categories[1]["category"], "controller_scratch");
            assert!(categories[1]["failure"].is_null());
        });
    }

    /// A sweep whose budget is gone must report resumable work, not a fault.
    ///
    /// This is the regression that disabled scheduled retention in production:
    /// a timed-out category set `failure`, the aggregate counted it as failed,
    /// and a run that had already reclaimed bytes exited non-zero. The
    /// scheduler counted those as `consecutive_failures` until it disabled
    /// `automatic-retention` outright (#12727).
    #[test]
    fn exhausted_budget_reports_resumable_continuation_instead_of_failure() {
        homeboy::test_support::with_isolated_home(|_root| {
            let expired = SystemTime::now()
                .checked_sub(Duration::from_secs(60))
                .expect("expired deadline");

            let result = cleanup_inventory_with_deadline(
                CleanupArgs {
                    apply: false,
                    include: vec![
                        CleanupCategoryArg::RuntimeTmp,
                        CleanupCategoryArg::ControllerScratch,
                    ],
                    exclude: Vec::new(),
                    include_untagged: false,
                    older_than_days: None,
                    runtime_tmp_managed_older_than_days: None,
                    limit: None,
                    full: false,
                    cursor: None,
                    command: None,
                },
                Some(expired),
            )
            .expect("aggregate result");

            assert_eq!(
                result.exit_code, 0,
                "a resumable continuation must not fail the run"
            );
            assert_eq!(result.output["status"], "partial");
            assert_eq!(result.output["failed_category_count"], 0);
            assert_eq!(result.output["continuation_category_count"], 2);
            assert_eq!(result.output["continuation_required"], true);

            let categories = result.output["categories"].as_array().expect("categories");
            assert_eq!(categories.len(), 2);
            for category in categories {
                // Never started, so never timed out: deferred, not failed.
                assert_eq!(category["outcome"], "deferred");
                assert!(category["failure"].is_null(), "{category:#}");
                assert!(category["skip_reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with("deferred to the next pass")));
                assert!(
                    category["continuation_command"]
                        .as_str()
                        .is_some_and(|command| !command.is_empty()),
                    "a starved category must publish how to resume it"
                );
            }
        });
    }

    /// A category that times out before it dispatches has nothing to reclaim
    /// and nothing that failed. Its envelope must therefore report success
    /// while still exposing the continuation action, rather than fabricating
    /// a retention failure out of an idle sweep (#14956). Operator-visible
    /// evidence of the incomplete coverage — the aggregate's own `partial`
    /// status, `continuation_required`, and the replay action — stays intact.
    #[test]
    fn timed_out_scoped_cleanup_with_nothing_to_reclaim_still_succeeds_and_replays_the_aggregate_policy(
    ) {
        homeboy::test_support::with_isolated_home(|_root| {
            let expired = SystemTime::now()
                .checked_sub(Duration::from_secs(60))
                .expect("expired deadline");
            let result = cleanup_inventory_with_deadline(
                CleanupArgs {
                    apply: true,
                    include: vec![CleanupCategoryArg::RepoArtifacts],
                    exclude: Vec::new(),
                    include_untagged: true,
                    older_than_days: Some(7),
                    runtime_tmp_managed_older_than_days: None,
                    limit: Some(3),
                    full: true,
                    cursor: Some("next page".to_string()),
                    command: None,
                },
                Some(expired),
            )
            .expect("aggregate result");
            let mut result = result;
            assert_eq!(
                result.output["candidate_count"], 0,
                "a category that times out before dispatch inventories nothing"
            );
            finalize_synchronous_cleanup_result(&mut result);
            let envelope =
                crate::commands::utils::response::cli_response_for_json_result_for_command(
                    &Ok(result.output),
                    result.exit_code,
                    "cleanup",
                    None,
                );

            assert_eq!(envelope.exit_code, 0);
            assert!(envelope.success);
            assert_eq!(envelope.status, "succeeded");
            assert_eq!(
                envelope.data.as_ref().expect("data")["status"],
                "partial",
                "the incomplete coverage stays visible in the payload's own status"
            );
            assert_eq!(envelope.next_actions.len(), 1);
            assert_eq!(
                envelope.next_actions[0].command,
                "homeboy cleanup --include repo-artifacts --include-untagged --apply --older-than-days 7 --limit 3 --cursor 'next page' --full"
            );
        });
    }

    fn synchronous_continuation_result(
        candidate_count: u64,
        reconciliation_blocker_count: u64,
    ) -> CleanupInventoryResult {
        CleanupInventoryResult {
            output: serde_json::json!({
                "status": "partial",
                "continuation_required": true,
                "candidate_count": candidate_count,
                "failed_category_count": 0,
                "reconciliation_blocker_count": reconciliation_blocker_count,
            }),
            exit_code: 0,
        }
    }

    /// #14956: a bounded pass that timed out inventorying categories with
    /// nothing to reclaim and nothing blocked on reconciliation is truthful
    /// degraded coverage, not a synchronous failure. Un-inventoried
    /// reclaimable candidates, or records blocked on reconciliation (excluded
    /// from `candidate_count`), are outstanding work a one-shot synchronous
    /// caller cannot resume on its own, so they still fail.
    #[test]
    fn synchronous_continuation_fails_only_when_reclaim_work_is_pending() {
        for (candidates, blockers, exit_code, status) in [
            (0, 0, 0, "partial"),
            (4, 0, 1, "partial_failure"),
            (0, 2, 1, "partial_failure"),
        ] {
            let mut result = synchronous_continuation_result(candidates, blockers);
            finalize_synchronous_cleanup_result(&mut result);
            let case = format!("candidates={candidates} blockers={blockers}");
            assert_eq!(result.exit_code, exit_code, "{case}");
            assert_eq!(result.output["status"], status, "{case}");
        }
    }

    /// The budget check runs before dispatch, so no phase is ever started
    /// with a zero timeout, and once one phase is deferred every later phase
    /// is too: a pass runs a prefix of its order.
    #[test]
    fn pass_budget_admits_a_prefix_and_defers_the_rest() {
        let ample = SystemTime::now()
            .checked_add(Duration::from_secs(60))
            .expect("ample deadline");
        let mut budget = CleanupPassBudget::until(Some(ample));
        assert!(matches!(
            budget.admit(CLEANUP_CATEGORY_MINIMUM_BUDGET),
            CleanupPhaseAdmission::Run(Some(deadline)) if deadline == ample
        ));
        // A phase needing more than remains is deferred, and so is every
        // later phase, even one that would fit.
        assert!(matches!(
            budget.admit(Duration::from_secs(120)),
            CleanupPhaseAdmission::Deferred(_)
        ));
        assert!(matches!(
            budget.admit(CLEANUP_CATEGORY_MINIMUM_BUDGET),
            CleanupPhaseAdmission::Deferred(_)
        ));

        let expired = SystemTime::now()
            .checked_sub(Duration::from_secs(1))
            .expect("expired deadline");
        assert!(matches!(
            CleanupPassBudget::until(Some(expired)).admit(CLEANUP_CATEGORY_MINIMUM_BUDGET),
            CleanupPhaseAdmission::Deferred(_)
        ));
        assert!(matches!(
            CleanupPassBudget::until(None).admit(Duration::from_secs(3600)),
            CleanupPhaseAdmission::Run(None)
        ));
    }

    #[test]
    fn automatic_retention_remote_workspace_cursor_resumes_and_resets() {
        homeboy::test_support::with_isolated_home(|root| {
            use homeboy::core::config::ConfigEntity;
            use homeboy::runner::runners::Runner;

            let roots = homeboy::core::paths::PathRoots::from_environment().unwrap();
            let runner_root = root.path().join("runner-root");
            let workspaces = runner_root.join("_lab_workspaces");
            for name in ["a", "b"] {
                let workspace = workspaces.join(name);
                std::fs::create_dir_all(&workspace).unwrap();
                let state = workspaces.join(format!("{name}-homeboy-state"));
                std::fs::create_dir_all(&state).unwrap();
                std::fs::write(
                    state.join("runner-workspace.json"),
                    serde_json::json!({
                        "schema": "homeboy/runner-workspace/v1",
                        "local_path": root.path().join("missing-source"),
                    })
                    .to_string(),
                )
                .unwrap();
            }
            std::fs::create_dir_all(Runner::config_dir_in_root(roots.config())).unwrap();
            std::fs::write(Runner::config_path_in_root(roots.config(), "cursor-test"),
                serde_json::json!({"id": "cursor-test", "kind": "local", "workspace_root": runner_root}).to_string()).unwrap();
            let begin = || {
                cleanup::begin_automatic_retention_pass(
                    homeboy::core::observation::ObservationStore::open_initialized_for_lifecycle()
                        .unwrap(),
                    cleanup::AutomaticRetentionKind::Controller,
                    SystemTime::now(),
                )
                .unwrap()
                .unwrap()
            };
            // One workspace per page, so a single pass cannot finish the scan.
            let mut policy = cleanup::resolve_cleanup_policy(Default::default()).unwrap();
            policy.runner_min_age_hours = 0;
            policy.runner_workspace_page_limit = 1;
            // The production phase: the pass's stored cursors in, the page out.
            let run_phase = |pass: &mut cleanup::AutomaticRetentionPass| {
                let cursors = serde_json::to_string(pass.remote_workspace_cursors()).unwrap();
                // The production per-runner body, minus the connection check
                // a local test runner cannot pass.
                let options = workspace_prune_page_options(
                    policy,
                    false,
                    Some(&cursors),
                    "cursor-test",
                    None,
                );
                let (page, _) = prune_automatic_workspace_page("cursor-test", options).unwrap();
                let paths: Vec<String> = page
                    .candidates
                    .iter()
                    .map(|candidate| candidate.remote_path.clone())
                    .collect();
                save_remote_workspace_cursors(
                    pass,
                    &[remote_workspace_category(page, false).unwrap()],
                );
                paths
            };

            let mut first = begin();
            // An obsolete cursor restarts the scan instead of stranding the runner.
            first.set_remote_workspace_cursor(
                "cursor-test".to_string(),
                Some("obsolete".to_string()),
            );
            let first_page = run_phase(&mut first);
            assert_eq!(first_page.len(), 1);
            assert!(first.remote_workspace_cursors().contains_key("cursor-test"));
            first.finish("partial", None).unwrap();

            let mut second = begin();
            let second_page = run_phase(&mut second);
            assert_eq!(second_page.len(), 1);
            assert_ne!(
                second_page, first_page,
                "second pass resumes past the first page"
            );
            second.finish("partial", None).unwrap();

            // The third page finds the end: the scan is complete and the cursor is
            // cleared, so the next pass starts again from the beginning.
            let mut third = begin();
            assert!(run_phase(&mut third).is_empty());
            third.finish("completed", None).unwrap();
            assert!(begin().remote_workspace_cursors().is_empty());
        });
    }

    /// A daemon storage pass whose budget is spent removes one remote workspace,
    /// persists its cursor, and the next pass resumes from it, instead of
    /// draining the whole backlog past the pass deadline.
    #[test]
    fn daemon_storage_remote_workspace_pass_stops_at_its_deadline_and_resumes() {
        homeboy::test_support::with_isolated_home(|root| {
            use homeboy::core::config::ConfigEntity;
            use homeboy::runner::runners::Runner;

            const BACKLOG: usize = 4;
            let roots = homeboy::core::paths::PathRoots::from_environment().unwrap();
            let runner_root = root.path().join("runner-root");
            let workspaces = runner_root.join("_lab_workspaces");
            for index in 0..BACKLOG {
                let name = format!("backlog-{index}");
                let workspace = workspaces.join(&name);
                std::fs::create_dir_all(&workspace).unwrap();
                std::fs::write(workspace.join("file.txt"), "orphan\n").unwrap();
                let state = workspaces.join(format!("{name}-homeboy-state"));
                std::fs::create_dir_all(&state).unwrap();
                std::fs::write(
                    state.join("runner-workspace.json"),
                    serde_json::json!({
                        "schema": "homeboy/runner-workspace/v1",
                        "local_path": root.path().join("missing-source"),
                    })
                    .to_string(),
                )
                .unwrap();
            }
            std::fs::create_dir_all(Runner::config_dir_in_root(roots.config())).unwrap();
            std::fs::write(Runner::config_path_in_root(roots.config(), "deadline-test"),
                serde_json::json!({"id": "deadline-test", "kind": "local", "workspace_root": runner_root}).to_string()).unwrap();
            let mut policy = cleanup::resolve_cleanup_policy(Default::default()).unwrap();
            policy.runner_min_age_hours = 0;
            let remaining = || {
                (0..BACKLOG)
                    .filter(|index| workspaces.join(format!("backlog-{index}")).exists())
                    .count()
            };
            // The production per-runner body under a spent pass budget, minus
            // the connection check a local test runner cannot pass.
            let run_pass = || {
                let mut pass = cleanup::begin_automatic_retention_pass(
                    homeboy::core::observation::ObservationStore::open_initialized_for_lifecycle()
                        .unwrap(),
                    cleanup::AutomaticRetentionKind::DaemonStorage,
                    SystemTime::now(),
                )
                .unwrap()
                .unwrap();
                let cursors = serde_json::to_string(pass.remote_workspace_cursors()).unwrap();
                let started = Instant::now();
                let options = workspace_prune_page_options(
                    policy,
                    true,
                    Some(&cursors),
                    "deadline-test",
                    Some(Instant::now()),
                );
                let (page, _) = prune_automatic_workspace_page("deadline-test", options).unwrap();
                assert!(started.elapsed() < Duration::from_secs(10));
                let removed = page.removed.len();
                assert!(
                    page.skipped.is_empty(),
                    "skipped workspaces: {:?}",
                    page.skipped
                );
                save_remote_workspace_cursors(
                    &mut pass,
                    &[remote_workspace_category(page, true).unwrap()],
                );
                let saved = pass
                    .remote_workspace_cursors()
                    .contains_key("deadline-test");
                pass.finish("partial", None).unwrap();
                (removed, saved)
            };

            for pass in 1..=BACKLOG {
                let (removed, saved) = run_pass();
                assert_eq!(removed, 1, "pass {pass} overran its spent budget");
                assert!(saved, "pass {pass} did not persist its resume cursor");
                assert_eq!(remaining(), BACKLOG - pass);
            }
        });
    }

    /// Every unattended phase is in the one rotation, and a pass resumes at
    /// the phase the previous pass deferred first.
    #[test]
    fn automatic_retention_rotation_resumes_at_the_first_deferred_phase() {
        let canonical = automatic_retention_rotation(None);
        assert_eq!(canonical[0], AutomaticRetentionPhase::RepoArtifacts);
        assert_eq!(
            canonical.len(),
            AUTOMATIC_RETENTION_CATEGORIES.len() + 3,
            "repo artifacts, every category, cargo targets and runtime temp"
        );
        for category in AUTOMATIC_RETENTION_CATEGORIES {
            assert!(canonical.contains(&AutomaticRetentionPhase::Category(category)));
        }

        let resumed = automatic_retention_rotation(Some("controller_scratch"));
        assert_eq!(resumed[0].name(), "controller_scratch");
        assert_eq!(resumed.len(), canonical.len());
        let wrapped = resumed
            .iter()
            .position(|phase| *phase == canonical[0])
            .unwrap();
        assert_eq!(&resumed[wrapped..], &canonical[..canonical.len() - wrapped]);

        assert_eq!(
            automatic_retention_rotation(Some("retired-phase")),
            canonical
        );
    }

    /// #20938: with no free inode the job cannot be submitted, but a store that
    /// still opens lets the requested categories run with all their guards.
    #[test]
    fn cleanup_that_cannot_be_submitted_runs_here_only_when_storage_is_exhausted() {
        homeboy::test_support::with_isolated_home(|_| {
            let args = || CleanupArgs {
                apply: true,
                include: vec![CleanupCategoryArg::ControllerScratch],
                exclude: Vec::new(),
                include_untagged: false,
                older_than_days: None,
                runtime_tmp_managed_older_than_days: None,
                limit: None,
                full: false,
                cursor: None,
                command: None,
            };
            let run = |error| {
                cleanup_without_submission(args(), error, || cleanup::StoreAvailability::Available)
            };
            let (output, exit_code) = run(homeboy::core::Error::storage_exhausted(
                "No space left on device (os error 28)",
                None,
            ))
            .expect("synchronous cleanup");
            assert_eq!(exit_code, 0, "{output:#}");
            assert_eq!(output["categories"][0]["category"], "controller_scratch");
            assert_eq!(output["execution"]["durable"], false);

            let error = run(homeboy::core::Error::internal_unexpected("daemon is down"))
                .expect_err("other failures are reported");
            assert_eq!(error.message, "daemon is down");
        });
    }

    #[test]
    fn automatic_retention_resumes_cook_baselines_where_it_stopped() {
        homeboy::test_support::with_isolated_home(|_| {
            let mut config = defaults::load_config();
            config.retention.limit = 1;
            defaults::save_config(&config).unwrap();
            let artifacts = homeboy::core::artifacts::root().unwrap();
            let paths = ["baseline-a", "baseline-b", "baseline-c"].map(|name| {
                let path = artifacts.join("cook-baseline").join(name);
                std::fs::create_dir_all(&path).unwrap();
                path.canonicalize().unwrap()
            });
            for (index, expected) in paths.iter().enumerate() {
                let (output, code) = automatic_retention().unwrap();
                assert_eq!(code, 0, "{output:#}");
                let category = output["cleanup"]["categories"]["categories"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["category"] == "cook_baselines")
                    .unwrap();
                let path = expected.to_str().unwrap();
                assert_eq!(category["output"]["skipped"][0]["path"], path);
                let next = (index < paths.len() - 1).then_some(path);
                assert_eq!(category["output"]["next_cursor"].as_str(), next);
                let store =
                    homeboy::core::observation::ObservationStore::open_initialized().unwrap();
                let pass = cleanup::begin_automatic_retention_pass(
                    store,
                    cleanup::AutomaticRetentionKind::Controller,
                    SystemTime::now(),
                )
                .unwrap()
                .unwrap();
                assert_eq!(pass.category_cursor("cook_baselines"), next);
                // An entry at a saved boundary can disappear between passes.
                if index == 0 {
                    std::fs::remove_dir(expected).unwrap();
                }
            }
        });
    }

    #[test]
    fn automatic_terminal_retention_uses_the_current_age_policy() {
        use homeboy::core::observation::{NewRunRecordBuilder, ObservationStore, RunStatus};

        with_isolated_home(|_| {
            let mut config = defaults::load_config();
            config.retention.limit = 1;
            config.retention.terminal_run_days = 7;
            defaults::save_config(&config).unwrap();

            let store = ObservationStore::open_initialized().unwrap();
            let db = rusqlite::Connection::open(store.status().unwrap().path).unwrap();
            let finished_run = |days_ago| {
                let run = store
                    .start_run(NewRunRecordBuilder::new("fixture").build())
                    .unwrap();
                store.finish_run(&run.id, RunStatus::Fail, None).unwrap();
                let finished_at =
                    (chrono::Utc::now() - chrono::Duration::days(days_ago)).to_rfc3339();
                db.execute(
                    "UPDATE runs SET finished_at = ?1 WHERE id = ?2",
                    rusqlite::params![finished_at, run.id],
                )
                .unwrap();
                run.id
            };
            let expired = finished_run(60);
            let protected = finished_run(14);
            let run_pass = || {
                let (output, code) = automatic_retention().unwrap();
                assert_eq!(code, 0, "{output:#}");
                output["cleanup"]["categories"]["categories"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["category"] == "terminal_runs")
                    .unwrap()
                    .clone()
            };
            let open_pass = || {
                cleanup::begin_automatic_retention_pass(
                    ObservationStore::open_initialized().unwrap(),
                    cleanup::AutomaticRetentionKind::Controller,
                    SystemTime::now(),
                )
                .unwrap()
                .unwrap()
            };

            let first = run_pass();
            assert!(store.get_run(&expired).unwrap().is_none());
            let cursor = first["output"]["next_cursor"].as_str().unwrap();
            assert_eq!(open_pass().category_cursor("terminal_runs"), Some(cursor));

            config.retention.terminal_run_days = 30;
            defaults::save_config(&config).unwrap();
            let raised = run_pass();
            assert_eq!(raised["output"]["older_than_days"], 30);
            assert!(store.get_run(&protected).unwrap().is_some());
            assert!(open_pass().category_cursor("terminal_runs").is_none());

            let mut pass = open_pass();
            pass.set_category_cursor("terminal_runs", Some("not a cursor"));
            pass.finish("completed", None).unwrap();
            let expired = finished_run(60);
            let restarted = run_pass();
            assert_eq!(restarted["output"]["removed_run_count"], 1);
            assert!(store.get_run(&expired).unwrap().is_none());
            assert!(store.get_run(&protected).unwrap().is_some());
            assert!(open_pass().category_cursor("terminal_runs").is_none());
        });
    }

    #[test]
    fn a_category_locked_by_another_cleanup_is_deferred() {
        use fs4::fs_std::FileExt;
        use homeboy::core::observation::ObservationStore;
        use std::fs::{self, OpenOptions};

        for (category, include, owner) in [
            (
                "controller_scratch",
                "controller-scratch",
                "controller scratch cleanup",
            ),
            (
                "terminal_runs",
                "terminal-runs",
                "terminal-run retention apply",
            ),
        ] {
            with_isolated_home(|_| {
                let mut config = defaults::load_config();
                // Keep the existing scratch lock wait short without shortening the pass.
                config.retention.cleanup_category_max_seconds = 1;
                defaults::save_config(&config).unwrap();
                let store = ObservationStore::open_initialized().unwrap();
                let open_pass = || {
                    cleanup::begin_automatic_retention_pass(
                        ObservationStore::open_initialized().unwrap(),
                        cleanup::AutomaticRetentionKind::Controller,
                        SystemTime::now(),
                    )
                    .unwrap()
                    .unwrap()
                };
                let data = store.data_root().unwrap();
                let scratch = data.join("controller-scratch");
                let scratch_position = "controller-scratch-recovery:saved position";
                let lock = if category == "controller_scratch" {
                    fs::create_dir_all(&scratch).unwrap();
                    fs::write(scratch.join("resources.walk"), scratch_position).unwrap();
                    fs::File::open(&scratch).unwrap()
                } else {
                    let mut pass = open_pass();
                    pass.set_category_cursor(category, Some("saved position"));
                    pass.finish("completed", None).unwrap();
                    OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .write(true)
                        .open(data.join("terminal-run-retention.lock"))
                        .unwrap()
                };
                FileExt::lock_exclusive(&lock).unwrap();

                let (output, code) = automatic_retention().unwrap();
                assert_eq!(code, 0, "{category}: {output:#}");
                assert_eq!(output["status"], "partial");
                let inventory = &output["cleanup"]["categories"];
                assert_eq!(inventory["failed_category_count"], 0);
                let rows = inventory["categories"].as_array().unwrap();
                let row = rows.iter().find(|row| row["category"] == category).unwrap();
                assert_eq!(row["outcome"], "deferred");
                assert!(row["failure"].is_null());
                assert!(row["skip_reason"].as_str().unwrap().contains(owner));
                assert!(row["continuation_command"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("homeboy cleanup --include {include} --apply")));
                assert!(
                    rows.iter()
                        .filter(|row| row["category"] != category)
                        .all(|row| { row["outcome"] != "deferred" && row["failure"].is_null() }),
                    "{output:#}"
                );
                if category == "terminal_runs" {
                    assert_eq!(
                        open_pass().category_cursor(category),
                        Some("saved position")
                    );
                }
                if category == "controller_scratch" {
                    assert_eq!(
                        fs::read_to_string(scratch.join("resources.walk")).unwrap(),
                        scratch_position
                    );
                }
            });
        }
    }

    #[test]
    fn automatic_retention_failure_names_the_failed_category() {
        homeboy::test_support::with_isolated_home(|root| {
            let blocked_root = root.path().join("runtime-tmp-file");
            std::fs::write(&blocked_root, "not a directory").expect("runtime temp fixture");
            let previous = std::env::var_os("HOMEBOY_RUNTIME_TMPDIR");
            std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", &blocked_root);
            let release = homeboy::core::paths::artifact_root()
                .expect("artifact root")
                .join("release/repo/v1");
            std::fs::create_dir_all(&release).expect("release fixture");
            std::fs::write(release.join("asset"), vec![b'x'; 8192]).expect("release asset");

            let result = automatic_retention();

            match previous {
                Some(value) => std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", value),
                None => std::env::remove_var("HOMEBOY_RUNTIME_TMPDIR"),
            }

            let (output, exit_code) = result.expect("automatic retention result");
            assert_eq!(exit_code, 1);
            assert_eq!(output["status"], "partial_failure");
            assert_eq!(output["cleanup"]["categories"]["status"], "partial_failure");
            assert_eq!(output["state_key"], "automatic-retention/controller");
            assert_eq!(
                output["failure"],
                output["cleanup"]["categories"]["failure"]
            );
            let envelope =
                crate::commands::utils::response::cli_response_for_json_result_for_identity(
                    &Ok(output),
                    exit_code,
                    &crate::commands::utils::response::CommandIdentity {
                        command: "cleanup".into(),
                        operation: Some("automatic-retention".into()),
                    },
                    None,
                );
            let summary = envelope.summary.expect("failure summary");
            assert!(summary.contains("runtime_tmp"), "{summary}");
            assert!(
                summary.contains(&*blocked_root.to_string_lossy()),
                "{summary}"
            );
            let cause = std::fs::create_dir_all(&blocked_root).expect_err("path is a file");
            assert!(summary.contains(&cause.to_string()), "{summary}");
            let store =
                homeboy::core::observation::ObservationStore::open_initialized().expect("store");
            let record = store
                .coordination_record(cleanup::AUTOMATIC_RETENTION_NAMESPACE, "controller")
                .expect("read record")
                .expect("controller record");
            assert_eq!(record.state, "partial_failure");
            // Sizes the category sweeps measured outlive the pass; the runtime
            // temp walk that failed records none.
            let sizes = cleanup::measured_category_sizes(&store).expect("recorded sizes");
            let release_bytes = &sizes["release_artifacts"].bytes_by_root;
            assert!(release_bytes.values().sum::<u64>() >= 8192, "{sizes:?}");
            assert!(sizes.contains_key("shared_cargo_targets"), "{sizes:?}");
            assert!(!sizes.contains_key("runtime_tmp"), "{sizes:?}");
            assert!(store
                .coordination_lease_holders(cleanup::AUTOMATIC_RETENTION_NAMESPACE, "controller")
                .expect("holders")
                .is_empty());
        });
    }

    /// One phase that consumes the whole aggregate budget must not starve the
    /// phases after it forever.
    ///
    /// Lab, 2026-10-16: every pass of `cleanup automatic-retention` spent its
    /// 60 s budget before the category sweep began, so every category reported
    /// `timed_out` with a 0 ms deadline and reclaimed nothing, pass after pass,
    /// while the disk filled to 98%. A fixed-order pass restarts at the same
    /// phase every time, so whatever runs first owns the budget permanently.
    /// Across a handful of consecutive passes, every category must run.
    #[cfg(unix)]
    #[test]
    fn a_budget_draining_category_cannot_starve_later_categories_across_passes() {
        homeboy::test_support::with_isolated_home(|root| {
            let mut config = defaults::load_config();
            config.retention.automatic_retention_max_run_seconds = 1;
            defaults::save_config(&config).expect("save retention budget");
            let runtime_tmp = root.path().join("runtime-tmp");
            std::fs::create_dir_all(&runtime_tmp).expect("runtime temp root");
            // The first category in the sweep drains the entire budget.
            let fixture = root.path().join("drain-budget.sh");
            homeboy_test_support::write_executable(
                &fixture,
                "#!/bin/sh\n[ \"$1\" = terminal_runs ] && sleep 1.3\nexit 0\n",
                0o755,
            )
            .expect("write fixture");

            let previous_tmp = std::env::var_os("HOMEBOY_RUNTIME_TMPDIR");
            let previous_fixture = std::env::var_os(CLEANUP_CATEGORY_FIXTURE_ENV);
            std::env::set_var("HOMEBOY_RUNTIME_TMPDIR", &runtime_tmp);
            std::env::set_var(CLEANUP_CATEGORY_FIXTURE_ENV, &fixture);

            let passes = (0..4).map(|_| automatic_retention()).collect::<Vec<_>>();

            for (name, previous) in [
                ("HOMEBOY_RUNTIME_TMPDIR", previous_tmp),
                (CLEANUP_CATEGORY_FIXTURE_ENV, previous_fixture),
            ] {
                match previous {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }

            let mut ran = HashSet::new();
            let mut zero_deadline_timeouts = Vec::new();
            for pass in passes {
                let (output, _) = pass.expect("automatic retention pass");
                let rows = output["cleanup"]["categories"]["categories"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                for row in rows {
                    let category = row["category"].as_str().unwrap_or_default().to_string();
                    if row["outcome"] == CLEANUP_CATEGORY_OUTCOME_TIMED_OUT
                        && row["timeout_ms"] == 0
                    {
                        zero_deadline_timeouts.push(category);
                    } else if row["outcome"] != "deferred" {
                        // Started: it completed, or spent its own bounded turn.
                        ran.insert(category);
                    }
                }
            }
            let starved = AUTOMATIC_RETENTION_CATEGORIES
                .iter()
                .map(|category| cleanup_category_arg_name(category).replace('-', "_"))
                .filter(|category| !ran.contains(category))
                .collect::<Vec<_>>();
            assert!(
                starved.is_empty(),
                "categories never ran across 4 passes: {starved:?}"
            );
            // A category that never started was deferred, not timed out.
            assert!(
                zero_deadline_timeouts.is_empty(),
                "never-started categories reported as 0 ms timeouts: {zero_deadline_timeouts:?}"
            );
        });
    }

    /// A bare sweep gives every category its own bounded turn. One early
    /// category that exhausts its budget stops with its continuation, and
    /// the categories after it still run instead of being deferred because
    /// the earlier ones spent the time (#19831).
    #[cfg(unix)]
    #[test]
    fn bare_sweep_runs_every_category_after_an_early_category_times_out() {
        homeboy::test_support::with_isolated_home(|root| {
            // An aggregate budget the early category alone exceeds.
            let mut config = defaults::load_config();
            config.retention.cleanup_aggregate_max_seconds = 1;
            defaults::save_config(&config).expect("save retention budget");
            let runtime_tmp = root.path().join("runtime-tmp");
            std::fs::create_dir_all(&runtime_tmp).expect("runtime temp root");
            let fixture = root.path().join("hang-repo-artifacts.sh");
            homeboy_test_support::write_executable(
                &fixture,
                "#!/bin/sh\n[ \"$1\" = repo_artifacts ] && exec sleep 3\nexit 0\n",
                0o755,
            )
            .expect("write fixture");

            let previous = [
                ("HOMEBOY_RUNTIME_TMPDIR", runtime_tmp.into_os_string()),
                (CLEANUP_CATEGORY_FIXTURE_ENV, fixture.into_os_string()),
                (CLEANUP_CATEGORY_TIMEOUT_ENV, "1500".into()),
            ]
            .map(|(name, value)| {
                let previous = std::env::var_os(name);
                std::env::set_var(name, value);
                (name, previous)
            });

            let result = cleanup_inventory(CleanupArgs {
                apply: false,
                include: Vec::new(),
                exclude: Vec::new(),
                include_untagged: false,
                older_than_days: None,
                runtime_tmp_managed_older_than_days: None,
                limit: None,
                full: false,
                cursor: None,
                command: None,
            });

            for (name, previous) in previous {
                match previous {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }

            let output = result.expect("cleanup inventory").output;
            let categories = output["categories"].as_array().expect("categories");
            let row = |name: &str| {
                categories
                    .iter()
                    .find(|category| category["category"] == name)
                    .unwrap_or_else(|| panic!("{name} missing: {output:#}"))
            };
            let repo_artifacts = row("repo_artifacts");
            assert_eq!(
                repo_artifacts["outcome"], CLEANUP_CATEGORY_OUTCOME_TIMED_OUT,
                "{output:#}"
            );
            assert_eq!(
                repo_artifacts["continuation_command"],
                "homeboy cleanup --include repo-artifacts"
            );
            assert_eq!(
                row("caller_cargo_targets")["outcome"],
                "completed",
                "{output:#}"
            );
            let deferred = categories
                .iter()
                .filter(|category| category["outcome"] == CLEANUP_PHASE_OUTCOME_DEFERRED)
                .map(|category| category["category"].clone())
                .collect::<Vec<_>>();
            assert!(deferred.is_empty(), "deferred categories: {deferred:?}");
        });
    }

    #[test]
    fn runner_category_failures_are_typed_and_never_retry_a_placeholder() {
        let category = cleanup_category_failure(
            REMOTE_LAB_WORKSPACES_METADATA,
            true,
            None,
            None,
            homeboy::core::Error::internal_io("runner unavailable", None),
        );

        assert_eq!(
            category
                .failure
                .as_ref()
                .map(|failure| failure.code.as_str()),
            Some("internal.io_error")
        );
        assert_eq!(
            category.specialist_command,
            "homeboy cleanup --include remote-lab-workspaces --apply"
        );
        assert!(!category.specialist_command.contains("<runner>"));
    }

    #[test]
    fn default_category_output_is_a_bounded_collection_and_full_is_complete() {
        // The hourly `homeboy.retention` step failed every pass once a
        // category listed every run it touched past the workflow output limit.
        homeboy::test_support::with_isolated_home(|_| {
            let store =
                homeboy::core::observation::ObservationStore::open_initialized().expect("store");
            for _ in 0..30 {
                let run = store
                    .start_run(
                        homeboy::core::observation::NewRunRecordBuilder::new("bench").build(),
                    )
                    .expect("start");
                store
                    .finish_run(&run.id, homeboy::core::observation::RunStatus::Pass, None)
                    .expect("finish");
            }
            let inventory = |full| {
                let result = cleanup_inventory(CleanupArgs {
                    apply: false,
                    include: vec![CleanupCategoryArg::TerminalRuns],
                    exclude: Vec::new(),
                    include_untagged: false,
                    older_than_days: Some(0),
                    runtime_tmp_managed_older_than_days: None,
                    limit: None,
                    full,
                    cursor: None,
                    command: None,
                })
                .expect("inventory");
                result.output["categories"][0].clone()
            };
            let bounded = inventory(false);
            assert_eq!(bounded["candidate_count"], 30);
            let ids = bounded["output"]["candidate_run_ids"].as_array().unwrap();
            assert_eq!(ids.len(), OutputBudget::COLLECTION.max_items);
            let truncation = &bounded["output"]["candidate_run_ids_truncation"];
            assert_eq!(truncation["total_items"], 30);
            assert!(truncation["export_command"]
                .as_str()
                .unwrap()
                .ends_with("--full"));
            let full = inventory(true);
            assert_eq!(
                full["output"]["candidate_run_ids"]
                    .as_array()
                    .unwrap()
                    .len() as u64,
                full["candidate_count"].as_u64().unwrap()
            );
            assert!(full["output"].get("candidate_run_ids_truncation").is_none());
        });
    }

    #[test]
    fn only_runner_downloads_is_withheld_from_the_bare_sweep() {
        // A bare `homeboy cleanup --apply` must keep sweeping everything that
        // reclaims Homeboy's own byproducts. Only the operator-owned download
        // cache is withheld, and the withheld set is asserted exactly so a
        // future category cannot be quietly dropped from the default (#10564).
        assert_eq!(
            OPT_IN_ONLY_CATEGORIES.to_vec(),
            vec![CleanupCategoryArg::RunnerDownloads]
        );

        let bare = CleanupCategorySelection::new(Vec::new(), Vec::new());
        for category in [
            CleanupCategoryArg::CookBaselines,
            CleanupCategoryArg::RepoArtifacts,
            CleanupCategoryArg::TaskWorktrees,
            CleanupCategoryArg::TerminalRuns,
            CleanupCategoryArg::PersistedRunArtifacts,
            CleanupCategoryArg::OrphanedArtifactBytes,
            CleanupCategoryArg::RunnerBinaryCaches,
            CleanupCategoryArg::RemoteLabWorkspaces,
            CleanupCategoryArg::RuntimeTmp,
            CleanupCategoryArg::ControllerScratch,
            CleanupCategoryArg::SharedCargoTargets,
            CleanupCategoryArg::CallerCargoTargets,
            CleanupCategoryArg::LeakedTestHomes,
            CleanupCategoryArg::ReleaseArtifacts,
        ] {
            assert!(
                bare.includes(category),
                "bare cleanup must still sweep {category:?}"
            );
        }
        assert!(!bare.includes(CleanupCategoryArg::RunnerDownloads));
    }

    #[test]
    fn the_untagged_opt_in_is_replayable_and_visible_in_the_durable_request() {
        // #11128. A flag that widens a delete predicate has to survive into the
        // command an operator can re-run, and into the durable job record that
        // says what was asked for. Neither may report it by default.
        let mut args = CleanupArgs {
            apply: true,
            include: vec![CleanupCategoryArg::RunnerDownloads],
            exclude: Vec::new(),
            include_untagged: false,
            older_than_days: None,
            runtime_tmp_managed_older_than_days: None,
            limit: None,
            full: false,
            cursor: None,
            command: None,
        };

        let replay = cleanup_replay_command(&args, false, false);
        assert_eq!(replay, "homeboy cleanup --include runner-downloads --apply");
        let request = serde_json::to_value(&args).expect("serialize request");
        assert_eq!(
            CleanupJobDriver.public_request(&request).unwrap()["include_untagged"],
            serde_json::Value::Bool(false)
        );

        args.include_untagged = true;
        assert_eq!(
            cleanup_replay_command(&args, false, false),
            "homeboy cleanup --include runner-downloads --include-untagged --apply"
        );
        let request = serde_json::to_value(&args).expect("serialize request");
        assert_eq!(
            CleanupJobDriver.public_request(&request).unwrap()["include_untagged"],
            serde_json::Value::Bool(true)
        );
    }

    #[test]
    fn durable_partial_cleanup_is_terminal_failure_with_retained_evidence() {
        let completed = serde_json::json!({
            "phase": "partial_failure",
            "exit_code": 1,
            "evidence": {
                "status": "partial_failure",
                "failed_category_count": 2,
                "categories": [{ "category": "repo_artifacts", "outcome": "timed_out" }]
            }
        });

        let error = completed_cleanup_job_result(completed.clone())
            .expect_err("provider/category failure must fail the durable job");
        assert_eq!(error.details["kind"], "cleanup_partial_failure");
        assert_eq!(error.details["failed_category_count"], 2);
        assert_eq!(error.details["completed"], completed);

        let public = CleanupJobDriver
            .public_progress(&serde_json::json!({
                "phase": "category_failed",
                "category": "repo_artifacts",
                "outcome": "timed_out",
                "continuation_command": "homeboy cleanup --include repo-artifacts"
            }))
            .expect("public cleanup progress");
        assert_eq!(public["category"], "repo_artifacts");
        assert_eq!(public["outcome"], "timed_out");
        assert_eq!(
            public["continuation_command"],
            "homeboy cleanup --include repo-artifacts"
        );
    }

    #[test]
    fn aggregate_repo_artifact_roots_do_not_depend_on_the_caller_directory() {
        let repositories = [artifact_repository(), artifact_repository()];
        let configured = repositories
            .iter()
            .map(|repository| repository.path().canonicalize().expect("canonical root"))
            .collect::<Vec<_>>();
        let roots = repo_artifact_roots(configured.clone(), true, false, 100);

        assert_eq!(roots.roots.len(), 3);
        assert_eq!(roots.roots[0].0, "configured_component");
        assert_eq!(roots.roots[0].1.path.as_ref(), Some(&configured[0]));
        assert_eq!(roots.roots[1].0, "configured_component");
        assert_eq!(roots.roots[1].1.path.as_ref(), Some(&configured[1]));
        assert_eq!(roots.roots[2].0, "homeboy_source_checkout");
        assert!(roots.roots[2].1.self_artifacts);
        assert!(roots
            .roots
            .iter()
            .all(|(_, options)| options.path.is_some() || options.self_artifacts));
    }

    #[test]
    fn aggregate_repo_artifact_roots_deduplicate_configured_paths_and_preserve_apply() {
        let repository = artifact_repository();
        let root = repository.path().canonicalize().expect("canonical root");
        let roots = repo_artifact_roots(vec![root.clone(), root.clone()], false, true, 7);

        assert_eq!(roots.roots.len(), 1);
        assert_eq!(roots.roots[0].0, "configured_component");
        assert_eq!(roots.roots[0].1.path, Some(root));
        assert!(roots.roots[0].1.apply);
        assert_eq!(roots.roots[0].1.limit, Some(7));
    }

    #[test]
    fn aggregate_repo_artifact_roots_reject_relative_persisted_paths() {
        let roots = repo_artifact_roots(vec![PathBuf::from(".")], false, false, 100);

        assert!(roots.roots.is_empty());
        assert_eq!(roots.diagnostics.len(), 1);
        assert_eq!(roots.diagnostics[0].path.as_deref(), Some("."));
        assert_eq!(
            roots.diagnostics[0].error.as_deref(),
            Some("configured component local_path must be absolute")
        );
    }

    #[test]
    fn aggregate_repo_artifact_roots_deduplicate_paths_with_one_git_root() {
        let repository = TempDir::new().expect("repository");
        homeboy_test_support::git::GitFixture::new(repository.path())
            .try_execute(&["init", "-b", "main"])
            .expect("initialize repository");
        let subdirectory = repository.path().join("packages/component");
        std::fs::create_dir_all(&subdirectory).expect("component directory");

        let roots = repo_artifact_roots(
            vec![subdirectory, repository.path().to_path_buf()],
            false,
            false,
            100,
        );

        assert_eq!(roots.roots.len(), 1);
        assert_eq!(
            roots.roots[0].1.path.as_deref(),
            Some(
                repository
                    .path()
                    .canonicalize()
                    .expect("canonical repository")
                    .as_path()
            )
        );
    }

    /// A git repository with one ignored `target/` artifact.
    fn artifact_repository() -> TempDir {
        let repository = TempDir::new().expect("repository");
        homeboy_test_support::git::GitFixture::new(repository.path())
            .try_execute(&["init", "-b", "main"])
            .expect("initialize repository");
        std::fs::write(repository.path().join(".gitignore"), "target/\n")
            .expect("target ignore rule");
        homeboy_test_support::git::GitFixture::new(repository.path())
            .try_execute(&["add", ".gitignore"])
            .expect("stage ignore rule");
        homeboy_test_support::git::GitFixture::new(repository.path())
            .try_execute(&[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "initial",
            ])
            .expect("commit ignore rule");
        std::fs::create_dir_all(repository.path().join("target/debug")).expect("target directory");
        std::fs::write(repository.path().join("target/debug/app"), "artifact")
            .expect("target artifact");
        repository
    }

    #[test]
    fn invalid_owned_root_does_not_abort_other_repo_artifact_roots() {
        let repository = artifact_repository();
        let mut roots =
            repo_artifact_roots(vec![repository.path().to_path_buf()], false, false, 100).roots;
        let mut invalid = roots[0].clone();
        invalid.1.path = Some(PathBuf::from("/does/not/exist"));
        roots.insert(0, invalid);
        let output = cleanup_repo_artifact_roots(roots, None);

        assert_eq!(output.diagnostics.len(), 2);
        assert!(!output.diagnostics[0].success);
        assert!(output.diagnostics[1].success);
        assert_eq!(output.candidate_count, 1);
    }

    /// A configured root outside any git checkout -- a deployed plugin
    /// directory (#17394) or a removed worktree (#19831) -- owns no repository
    /// artifacts. It is a named `not_a_git_checkout` skip, and the category
    /// still inventories the remaining roots and completes.
    #[test]
    fn non_git_configured_roots_are_named_skips_and_repo_artifacts_completes() {
        homeboy::test_support::with_isolated_home(|home| {
            let repository = artifact_repository();
            let deployed = TempDir::new().expect("deployed plugin directory");
            let removed_worktree = home.path().join("removed-worktree");
            let components = home.path().join(".config/homeboy/components");
            std::fs::create_dir_all(&components).expect("components directory");
            for (id, path) in [
                ("checkout", repository.path()),
                ("deployed", deployed.path()),
                ("removed", removed_worktree.as_path()),
            ] {
                std::fs::write(
                    components.join(format!("{id}.json")),
                    serde_json::json!({ "id": id, "local_path": path }).to_string(),
                )
                .expect("register component");
            }

            let result = cleanup_inventory(CleanupArgs {
                apply: false,
                include: vec![CleanupCategoryArg::RepoArtifacts],
                exclude: Vec::new(),
                include_untagged: false,
                older_than_days: None,
                runtime_tmp_managed_older_than_days: None,
                limit: None,
                full: false,
                cursor: None,
                command: None,
            })
            .expect("cleanup inventory");

            let category = &result.output["categories"][0];
            assert_eq!(category["category"], "repo_artifacts", "{category:#}");
            assert_eq!(category["outcome"], "completed", "{category:#}");
            assert!(category["failure"].is_null(), "{category:#}");
            assert_eq!(category["candidate_count"], 1, "{category:#}");
            let skipped = category["output"]
                .as_array()
                .expect("root diagnostics")
                .iter()
                .filter(|root| root["skip_reason"] == REPO_ARTIFACT_SKIP_NOT_A_GIT_CHECKOUT)
                .filter_map(|root| root["path"].as_str().map(PathBuf::from))
                .collect::<HashSet<_>>();
            assert_eq!(
                skipped,
                HashSet::from([deployed.path().to_path_buf(), removed_worktree]),
                "{category:#}"
            );
            assert_eq!(result.exit_code, 0, "{:#}", result.output);
        });
    }

    #[test]
    fn cleanup_inventory_static_metadata_preserves_specialist_commands() {
        let cases = [
            (
                REPO_ARTIFACTS_METADATA,
                "repo_artifacts",
                "repo-artifacts",
                "homeboy cleanup artifacts",
                "homeboy cleanup artifacts --apply",
            ),
            (
                TASK_WORKTREES_METADATA,
                "task_worktrees",
                "task-worktrees",
                "homeboy worktree cleanup --cleanup-branches",
                "homeboy worktree cleanup --cleanup-branches --apply",
            ),
            (
                TERMINAL_RUNS_METADATA,
                "terminal_runs",
                "terminal-runs",
                "homeboy cleanup --include terminal-runs",
                "homeboy cleanup --include terminal-runs --apply",
            ),
            (
                PERSISTED_RUN_ARTIFACTS_METADATA,
                "persisted_run_artifacts",
                "persisted-run-artifacts",
                "homeboy cleanup --include persisted-run-artifacts",
                "homeboy cleanup --include persisted-run-artifacts --apply",
            ),
            (
                ORPHANED_ARTIFACT_BYTES_METADATA,
                "orphaned_artifact_bytes",
                "orphaned-artifact-bytes",
                "homeboy cleanup --include orphaned-artifact-bytes",
                "homeboy cleanup --include orphaned-artifact-bytes --apply",
            ),
            (
                RUNNER_DOWNLOADS_METADATA,
                "runner_downloads",
                "runner-downloads",
                "homeboy runs artifact cleanup-downloads",
                "homeboy runs artifact cleanup-downloads --apply",
            ),
            (
                RUNNER_BINARY_CACHES_METADATA,
                "runner_binary_caches",
                "runner-binary-caches",
                "homeboy runner cache-prune <runner>",
                "homeboy runner cache-prune <runner> --apply",
            ),
            (
                RUNTIME_TMP_METADATA,
                "runtime_tmp",
                "runtime-tmp",
                "homeboy self cleanup-runtime-tmp",
                "homeboy self cleanup-runtime-tmp --apply",
            ),
            (
                SHARED_CARGO_TARGETS_METADATA,
                "shared_cargo_targets",
                "shared-cargo-targets",
                "homeboy cleanup --include shared-cargo-targets",
                "homeboy cleanup --include shared-cargo-targets --apply",
            ),
            (
                CONTROLLER_SCRATCH_METADATA,
                "controller_scratch",
                "controller-scratch",
                "homeboy cleanup --include controller-scratch",
                "homeboy cleanup --include controller-scratch --apply",
            ),
            (
                LEAKED_TEST_HOMES_METADATA,
                "leaked_test_homes",
                "leaked-test-homes",
                "homeboy cleanup --include leaked-test-homes",
                "homeboy cleanup --include leaked-test-homes --apply",
            ),
            (
                RELEASE_ARTIFACTS_METADATA,
                "release_artifacts",
                "release-artifacts",
                "homeboy cleanup --include release-artifacts",
                "homeboy cleanup --include release-artifacts --apply",
            ),
        ];

        for (metadata, category, include_arg, dry_run_command, apply_command) in cases {
            assert_eq!(metadata.category, category);
            assert_eq!(metadata.include_arg, include_arg);
            assert_eq!(metadata.specialist_command(false), dry_run_command);
            assert_eq!(metadata.specialist_command(true), apply_command);
            assert_eq!(
                metadata.canonical_cleanup_command(false),
                format!("homeboy cleanup --include {include_arg}")
            );
            assert_eq!(
                metadata.canonical_cleanup_command(true),
                format!("homeboy cleanup --include {include_arg} --apply")
            );
        }
    }

    #[test]
    fn managed_runtime_tmp_override_is_preserved_in_followup_commands() {
        assert_eq!(
            runtime_tmp_commands(false, 0),
            (
                "homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 0"
                    .to_string(),
                "homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 0"
                    .to_string(),
            )
        );
        assert_eq!(
            runtime_tmp_commands(true, 1),
            (
                "homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 1 --apply"
                    .to_string(),
                "homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 1 --apply"
                    .to_string(),
            )
        );
    }

    #[test]
    fn task_worktree_cleanup_separates_mixed_and_blocked_only_actions() {
        let mixed = task_worktrees_category(
            WorktreeCleanupOutput {
                dry_run: true,
                counts: worktree::WorktreeCleanupCounts {
                    candidates: 1,
                    skipped: 1,
                    reconciliation_blockers: 1,
                    ..Default::default()
                },
                candidates: Vec::new(),
                removed: Vec::new(),
                skipped: Vec::new(),
                next_cursor: None,
                continuation: None,
            },
            false,
        )
        .expect("mixed category");
        assert_eq!(mixed.candidate_count, 1);
        assert_eq!(mixed.reconciliation_blocker_count, 1);
        assert_eq!(mixed.skipped_count, 1);
        // No skipped record is reconcilable, so no reconcile action is offered.
        assert!(mixed.reconciliation_command.is_none());
        let mut mixed = mixed;
        mixed.reconciliation_command = Some("homeboy worktree inventory --apply".to_string());
        let mixed_actions = cleanup_actionable(&[mixed], false);
        assert_eq!(
            mixed_actions.next_actions[0].command,
            "homeboy worktree inventory --apply"
        );
        assert_eq!(
            mixed_actions.next_actions[1].command,
            "homeboy worktree cleanup --cleanup-branches --apply"
        );

        let blocked = task_worktrees_category(
            WorktreeCleanupOutput {
                dry_run: true,
                counts: worktree::WorktreeCleanupCounts {
                    skipped: 4,
                    reconciliation_blockers: 4,
                    ..Default::default()
                },
                candidates: Vec::new(),
                removed: Vec::new(),
                skipped: Vec::new(),
                next_cursor: None,
                continuation: None,
            },
            false,
        )
        .expect("blocked category");
        assert_eq!(blocked.candidate_count, 0);
        assert_eq!(blocked.reconciliation_blocker_count, 4);
        assert_eq!(blocked.skipped_count, 4);
        assert!(blocked.reconciliation_command.is_none());
        assert!(cleanup_actionable(&[blocked], false)
            .next_actions
            .is_empty());
    }

    #[test]
    fn remote_workspace_cleanup_uses_authoritative_runner_session_state() {
        let cases = [
            (RunnerSessionState::Connected, false, true),
            (RunnerSessionState::Disconnected, true, false),
            (RunnerSessionState::Recorded, true, false),
        ];

        for (state, connected, expected) in cases {
            let report = RunnerStatusReport {
                runner_id: "lab".to_string(),
                connected,
                state,
                session: None,
                stale_daemon: None,
                configured_job_binary_build_identity: None,
                daemon_freshness: None,
                active_jobs: Vec::new(),
                active_runner_jobs: Vec::new(),
                stale_runner_jobs: Vec::new(),
                active_job_count: 0,
                stale_runner_job_count: 0,
                active_job_state: RunnerActiveJobState::NotQueried,
                active_job_source: None,
                active_job_error: None,
                recent_observation_failure: None,
                session_path: "/tmp/lab.json".to_string(),
            };

            assert_eq!(
                remote_workspace_cleanup_connected(&report),
                expected,
                "state={:?}",
                report.state
            );
        }
    }

    #[test]
    fn cleanup_artifacts_summary_emphasizes_operator_counts() {
        let payload = json!({
            "command": "cleanup.artifacts",
            "mode": "dry_run",
            "root": "/tmp/homeboy repo",
            "worktree_count": 2,
            "candidate_count": 3,
            "skipped_count": 2,
            "applied_count": 0,
            "remaining_count": 3,
            "estimated_bytes": 1572864,
            "reclaimed_bytes": 0,
            "next_command": "homeboy cleanup artifacts --path '/tmp/homeboy repo' --temp-root /tmp/review --sort size --limit 7 --merged-only --apply",
            "candidates": [],
            "skipped": [
                { "reason": "artifact path contains tracked or staged source changes" },
                { "reason": "artifact path contains tracked or staged source changes" }
            ],
            "applied": []
        });

        let summary = render_artifact_cleanup_summary(&payload).expect("summary");

        assert!(summary.contains("Artifact cleanup summary\n"));
        assert!(summary.contains("Candidates: 3\n"));
        assert!(summary.contains("Applied: 0\n"));
        assert!(summary.contains("Remaining candidates: 3\n"));
        assert!(summary.contains("Estimated reclaimable: 1.5 MiB\n"));
        assert!(summary.contains("Reclaimed: 0 B\n"));
        assert!(
            summary.contains("  - artifact path contains tracked or staged source changes: 2\n")
        );
        assert!(summary.contains(
            "Next safe command: homeboy cleanup artifacts --path '/tmp/homeboy repo' --temp-root /tmp/review --sort size --limit 7 --merged-only --apply\n"
        ));
    }

    /// The completion line follows the post-apply remaining count and scan
    /// completeness, never the mode: a summary must not claim completion while
    /// candidates remain, and a partial scan keeps its bounded continuation.
    #[test]
    fn cleanup_artifacts_summary_completion_follows_remaining_candidates() {
        let cases = [
            (
                json!({
                    "command": "cleanup.artifacts", "mode": "apply", "root": "/tmp/homeboy",
                    "candidate_count": 4, "skipped_count": 1, "applied_count": 3,
                    "remaining_count": 0, "estimated_bytes": 4096, "reclaimed_bytes": 3072,
                    "skipped": [{ "reason": "worktree branch is not merged into its upstream" }]
                }),
                vec![
                    "Mode: apply\n",
                    "Remaining candidates: 0\n",
                    "Reclaimed: 3.0 KiB\n",
                    "Cleanup complete: no eligible candidates remain.\n",
                ],
                vec!["Next safe command:"],
            ),
            (
                json!({
                    "command": "cleanup.artifacts", "mode": "dry_run", "root": "/tmp/homeboy",
                    "candidate_count": 18, "inspected_count": 18, "scan_complete": true,
                    "skipped_count": 0, "applied_count": 0, "remaining_count": 18,
                    "estimated_bytes": 1024, "reclaimed_bytes": 0, "skipped": []
                }),
                vec![
                    "Inventory: complete (18 artifact paths inspected)\n",
                    "Remaining candidates: 18\n",
                    "Cleanup incomplete; eligible artifacts may remain.\n",
                ],
                vec!["Cleanup complete: no eligible candidates remain."],
            ),
            (
                json!({
                    "command": "cleanup.artifacts", "mode": "apply", "root": "/tmp/homeboy",
                    "candidate_count": 2, "inspected_count": 2, "scan_complete": false,
                    "skipped_count": 0, "applied_count": 2, "remaining_count": 1,
                    "estimated_bytes": 4096, "reclaimed_bytes": 3072,
                    "next_command": "homeboy cleanup artifacts --path /tmp/homeboy --limit 2 --apply",
                    "skipped": []
                }),
                vec![
                    "Remaining candidates: 1\n",
                    "Inventory: partial (2 artifact paths inspected)\n",
                    "Next safe command: homeboy cleanup artifacts --path /tmp/homeboy --limit 2 --apply\n",
                ],
                vec!["Cleanup complete: no eligible candidates remain."],
            ),
        ];

        for (payload, present, absent) in cases {
            let summary = render_artifact_cleanup_summary(&payload).expect("summary");
            for line in present {
                assert!(summary.contains(line), "missing {line:?} in:\n{summary}");
            }
            for line in absent {
                assert!(
                    !summary.contains(line),
                    "unexpected {line:?} in:\n{summary}"
                );
            }
        }
    }

    #[test]
    fn cleanup_artifacts_summary_does_not_present_pressure_sizes_as_zero() {
        let payload = json!({
            "command": "cleanup.artifacts",
            "mode": "apply",
            "root": "/tmp/homeboy",
            "candidate_count": 1,
            "inspected_count": 1,
            "scan_complete": true,
            "size_estimates_complete": false,
            "skipped_count": 0,
            "applied_count": 1,
            "remaining_count": 0,
            "estimated_bytes": 0,
            "reclaimed_bytes": 4096,
            "observed_filesystem_available_delta_bytes": 4096,
            "candidates": [{
                "path": "/tmp/homeboy/target",
                "size_bytes": 0,
                "usage_measurement": "not_measured_pressure"
            }],
            "skipped": []
        });

        let summary = render_artifact_cleanup_summary(&payload).expect("summary");

        assert!(
            summary.contains("Measured candidate size (partial; pressure sizes omitted): 0 B\n")
        );
        assert!(summary.contains("Observed filesystem availability increase: 4.0 KiB\n"));
        assert!(summary.contains("size not measured (pressure) /tmp/homeboy/target\n"));
    }

    fn external_storage_output(
        inventory_complete: bool,
        unknown_bytes: u64,
        unsatisfied_native_contracts: Vec<cleanup::ExternalStorageUnsatisfiedContract>,
    ) -> cleanup::ExternalStorageCleanupOutput {
        cleanup::ExternalStorageCleanupOutput {
            provider_count: 1,
            candidate_count: 0,
            applied_count: 0,
            skipped_count: 0,
            estimated_bytes: 0,
            reclaimed_bytes: 0,
            unknown_bytes,
            unknown_bytes_is_lower_bound: !inventory_complete,
            inventory_complete,
            incomplete_roots: Vec::new(),
            unsatisfied_native_contracts,
            providers: Vec::new(),
        }
    }

    /// Three zero-candidate external-storage shapes must stay distinguishable:
    /// a partial inventory is a bounded continuation, an unsatisfied native
    /// contract is a distinct non-`completed` outcome with a typed blocker
    /// count (the regression that hid a 99 GB unreclaimed SQLite event table
    /// behind `outcome: completed`, #14955), and a satisfied empty probe is the
    /// genuine clean completion.
    #[test]
    fn external_storage_category_distinguishes_partial_unsatisfied_and_clean_results() {
        for (output, outcome, completeness, contracts, bounded) in [
            (
                external_storage_output(false, 12, Vec::new()),
                None,
                "partial",
                0,
                true,
            ),
            (
                external_storage_output(true, 0, vec![unsatisfied_contract_fixture()]),
                Some("contract_unsatisfied"),
                "complete",
                1,
                false,
            ),
            (
                external_storage_output(true, 0, Vec::new()),
                Some("completed"),
                "complete",
                0,
                false,
            ),
        ] {
            let category = external_storage_category(output, false)
                .expect("external storage category")
                .into_iter()
                .next()
                .expect("category");
            assert_eq!(category.category, "external_storage");
            assert_eq!(category.candidate_count, 0);
            if let Some(outcome) = outcome {
                assert_eq!(category.outcome, outcome);
            }
            assert_eq!(category.inventory_completeness, completeness, "{outcome:?}");
            assert_eq!(category.unsatisfied_native_contract_count, contracts);
            assert_eq!(is_bounded_continuation(&category), bounded, "{outcome:?}");
        }
    }

    fn unsatisfied_contract_fixture() -> cleanup::ExternalStorageUnsatisfiedContract {
        cleanup::ExternalStorageUnsatisfiedContract {
            provider_id: "pi.external-storage-retention".to_string(),
            contract_id: "pi.db.compact-events.v1".to_string(),
            invocation: "pi db event-log-status".to_string(),
            failure: "SQL syntax error".to_string(),
        }
    }

    /// An unsatisfied native contract must elevate the aggregate `status` and
    /// exit code out of a silent success, so a scheduled `homeboy cleanup
    /// --apply` reports `needs_attention` instead of flattening into a clean
    /// zero-candidate run (#14955).
    #[test]
    fn cleanup_inventory_status_and_exit_code_reflect_unsatisfied_native_contracts() {
        assert_eq!(cleanup_inventory_status(0, 0, 0), "succeeded");
        assert_eq!(cleanup_inventory_status(0, 1, 0), "partial_failure");
        assert_eq!(cleanup_inventory_exit_code(0, 0), 0);
        assert_eq!(cleanup_inventory_exit_code(0, 1), 1);
        // A failed category and an unsatisfied contract both elevate status;
        // neither one masks the other's presence in the exit code.
        assert_eq!(cleanup_inventory_status(1, 1, 0), "partial_failure");
        assert_eq!(cleanup_inventory_exit_code(1, 1), 1);
        // A bounded continuation alone, with no failures or unsatisfied
        // contracts, stays a resumable `partial`, not a failure (#12727).
        assert_eq!(cleanup_inventory_status(0, 0, 1), "partial");
    }

    /// The unsatisfied-contract next action names the concrete evidence
    /// command, distinct from the reconciliation-blocker action it sits
    /// alongside.
    #[test]
    fn cleanup_actionable_surfaces_an_investigate_action_for_unsatisfied_contracts() {
        let mut category = external_storage_category(
            external_storage_output(true, 0, vec![unsatisfied_contract_fixture()]),
            false,
        )
        .expect("external storage category")
        .into_iter()
        .next()
        .expect("category");
        category.specialist_command = "homeboy cleanup --include external-storage".to_string();
        let actionable = cleanup_actionable(&[category], false);
        assert_eq!(actionable.next_actions.len(), 1);
        assert_eq!(
            actionable.next_actions[0].label,
            "investigate external storage native contract"
        );
        assert_eq!(
            actionable.next_actions[0].command,
            "homeboy cleanup --include external-storage"
        );
    }

    #[test]
    fn cleanup_artifacts_summary_lists_candidates_in_payload_order_and_marks_truncation() {
        let summary_for = |sizes: &[u64]| {
            let candidates: Vec<_> = sizes
                .iter()
                .enumerate()
                .map(|(index, size)| {
                    json!({ "path": format!("/tmp/repo/target-{index}"), "size_bytes": size })
                })
                .collect();
            render_artifact_cleanup_summary(&json!({
                "command": "cleanup.artifacts",
                "mode": "dry_run",
                "root": "/tmp/repo",
                "candidate_count": sizes.len(),
                "skipped_count": 0,
                "applied_count": 0,
                "remaining_count": sizes.len(),
                "estimated_bytes": sizes.iter().sum::<u64>(),
                "reclaimed_bytes": 0,
                "candidates": candidates,
                "skipped": []
            }))
            .expect("summary")
        };

        let ordered = summary_for(&[2048, 1024]);
        assert!(ordered.contains("Rebuildable artifacts (showing 2 of 2):"));
        let first = ordered.find("  - 2.0 KiB /tmp/repo/target-0").unwrap();
        let second = ordered.find("  - 1.0 KiB /tmp/repo/target-1").unwrap();
        assert!(first < second);

        let truncated = summary_for(&[1024; 12]);
        assert!(truncated.contains("Rebuildable artifacts (showing 10 of 12):"));
        assert!(truncated.contains("Use --verbose for the full candidate list"));
        assert!(truncated.contains("--sort size --limit 10"));
        assert!(!truncated.contains("/tmp/repo/target-10"));
    }
}
