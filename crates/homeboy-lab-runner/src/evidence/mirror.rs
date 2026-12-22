use std::ops::Deref;
use std::time::Instant;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_task_lifecycle_event::{
    agent_task_run_plan_lifecycle_event_from_job_events,
    agent_task_run_plan_lifecycle_event_from_value,
};
use homeboy_core::api_jobs::{
    Job, JobArtifactMetadata, JobEvent, JobEventKind, JobStatus, RunnerJobLiveOutput,
    RunnerJobLogSnapshot,
};
use homeboy_core::error::{Error, ErrorCode, Result};
use homeboy_core::execution_contract::encode_uri_component;
use homeboy_core::notification_route::NotificationRoute;
use homeboy_core::observation::{
    ArtifactPublication, ArtifactPublicationType, ArtifactRecord, ObservationStore, RunRecord,
    RunStatus,
};
use homeboy_core::redaction::redact_argv_shell_display;
use homeboy_core::runner_download_cache::RunnerDownloadIntent;

use super::super::execution::{canonical_daemon_body, daemon_api_get, result_event_data};
use super::super::{load, Runner};
use super::detail::{
    explicit_observation_run_ids, remote_detail_artifacts, remote_detail_to_run_record,
};
use super::util::{
    job_status_as_run_status, local_job_run_id, ms_to_rfc3339, result_summary,
    runner_exec_run_label, runner_metadata, source_snapshot_from_result,
};

pub(super) const MIRRORED_REMOTE_EVENT_LIMIT: usize = 32;
pub(super) const MIRRORED_REMOTE_EVENT_MESSAGE_LIMIT: usize = 1_024;

#[derive(Debug)]
pub struct MirroredDaemonEvidence {
    pub run: RunRecord,
    pub runs: Vec<RunRecord>,
    pub patch: Option<Value>,
}

#[derive(Clone, Copy)]
pub(crate) struct MirrorEvidenceRequest<'a> {
    pub(crate) runner: &'a Runner,
    pub(crate) cwd: &'a str,
    pub(crate) command: &'a [String],
    pub(crate) job: &'a Job,
    pub(crate) events: &'a [JobEvent],
    pub(crate) result: &'a Value,
    pub(crate) run_id: Option<&'a str>,
    pub(crate) run_ownership: MirrorRunOwnership,
    pub(crate) notification_route: Option<&'a NotificationRoute>,
    pub(crate) existing: Option<&'a RunRecord>,
    pub(crate) cursor: Option<(u64, u64)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MirrorRunOwnership {
    Inferred,
    AgentTask,
    GenericRunnerExec,
}

impl<'a> MirrorEvidenceRequest<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "the request constructor names each borrowed evidence input"
    )]
    pub(crate) fn new(
        runner: &'a Runner,
        cwd: &'a str,
        command: &'a [String],
        job: &'a Job,
        events: &'a [JobEvent],
        result: &'a Value,
        run_id: Option<&'a str>,
        notification_route: Option<&'a NotificationRoute>,
    ) -> Self {
        Self {
            runner,
            cwd,
            command,
            job,
            events,
            result,
            run_id,
            run_ownership: MirrorRunOwnership::Inferred,
            notification_route,
            existing: None,
            cursor: None,
        }
    }

    pub(crate) fn with_agent_task_run(mut self) -> Self {
        self.run_ownership = MirrorRunOwnership::AgentTask;
        self
    }

    pub(crate) fn with_generic_runner_exec_run(mut self) -> Self {
        self.run_ownership = MirrorRunOwnership::GenericRunnerExec;
        self
    }
}

#[derive(Debug, Clone)]
struct SyntheticRunOwnership {
    run_id: String,
    publication_token: String,
}

#[derive(Debug, Clone)]
pub(super) struct MirroredJobRun {
    pub(super) run: RunRecord,
    synthetic_ownership: Option<SyntheticRunOwnership>,
}

impl Deref for MirroredJobRun {
    type Target = RunRecord;

    fn deref(&self) -> &Self::Target {
        &self.run
    }
}

fn discard_owned_synthetic_run(store: &ObservationStore, run: &MirroredJobRun) {
    if let Some(ownership) = &run.synthetic_ownership {
        store
            .discard_synthetic_run(&ownership.run_id, &ownership.publication_token)
            .ok();
    }
}

/// Terminal responses expose only controller-owned records, never the runner's
/// original artifact metadata or paths.
pub fn controller_artifact_metadata(runs: &[RunRecord]) -> Result<Vec<JobArtifactMetadata>> {
    let store = ObservationStore::open_initialized()?;
    controller_artifact_metadata_with(&store, runs, |path| {
        Ok(super::download::download_remote_artifact_with_intent(
            path,
            None,
            RunnerDownloadIntent::InternalFetch,
        )?
        .output_path)
    })
}

pub(super) fn controller_artifact_metadata_with(
    store: &ObservationStore,
    runs: &[RunRecord],
    mut download: impl FnMut(&str) -> Result<std::path::PathBuf>,
) -> Result<Vec<JobArtifactMetadata>> {
    let mut seen = std::collections::HashSet::new();
    let mut artifacts = Vec::new();
    for run in runs {
        for artifact in store.list_artifacts(&run.id)? {
            let artifact = if artifact.artifact_type == "remote_file"
                && artifact.metadata_json.get("agent_task").is_some()
            {
                terminal_agent_task_artifact_mirror(store, artifact, &mut download)?
            } else {
                artifact
            };
            if !seen.insert(artifact.id.clone()) {
                continue;
            }
            validate_controller_artifact_bytes(&artifact)?;
            let mut metadata = json!({
                "controller_run_id": artifact.run_id,
                "controller_owned": true,
            });
            // Verified directories have a retained path but no file download.
            let url = if artifact.artifact_type == "file" {
                metadata["fetch_command"] = json!(format!(
                    "homeboy runs artifact get {} {} -o <path>",
                    artifact.run_id, artifact.id
                ));
                homeboy_core::artifact_links::controller_artifact_url(&artifact)?
            } else {
                None
            };
            let unreachable_aliases =
                homeboy_core::artifact_links::unreachable_public_artifact_aliases(&artifact)
                    .iter()
                    .map(homeboy_core::artifact_links::public_artifact_url_validation_json)
                    .collect::<Vec<_>>();
            if !unreachable_aliases.is_empty() {
                metadata["unreachable_aliases"] = json!(unreachable_aliases);
            }
            artifacts.push(JobArtifactMetadata {
                id: artifact.id,
                name: None,
                path: Some(artifact.path),
                url,
                mime: Some(
                    artifact
                        .mime
                        .filter(|mime| !mime.is_empty())
                        .unwrap_or_else(|| "application/octet-stream".to_string()),
                ),
                size_bytes: artifact
                    .size_bytes
                    .and_then(|size| u64::try_from(size).ok()),
                sha256: artifact.sha256,
                metadata: Some(metadata),
            });
        }
    }
    Ok(artifacts)
}

/// Lifecycle projection retains the source reference even after owning the
/// bytes. Resolve that alias to the same stable copy used by lifecycle recovery.
fn terminal_agent_task_artifact_mirror(
    store: &ObservationStore,
    artifact: ArtifactRecord,
    download: impl FnOnce(&str) -> Result<std::path::PathBuf>,
) -> Result<ArtifactRecord> {
    let source = super::tokens::RemoteArtifactToken::parse(&artifact.path)?;
    let lineage = &artifact.metadata_json["agent_task"];
    let task_id = lineage["task_id"].as_str().filter(|id| !id.is_empty());
    let logical_id = lineage["logical_artifact_id"]
        .as_str()
        .filter(|id| !id.is_empty());
    let canonical_source = task_id.zip(logical_id).is_some_and(|(task, logical)| {
        homeboy_agents::agent_task_lifecycle::canonical_runner_artifact_ref(
            &source.runner_id,
            &artifact.run_id,
            task,
            logical,
        ) == artifact.path
    });
    let sha256 = artifact.sha256.as_deref().filter(|hash| !hash.is_empty());
    let size = artifact.size_bytes.filter(|size| *size >= 0);
    if source.run_id != artifact.run_id
        || source.artifact_id != artifact.id
        || !canonical_source
        || sha256.is_none()
        || size.is_none()
    {
        return Err(Error::validation_invalid_argument(
            "artifact.provenance",
            "terminal agent-task artifact reference lacks matching identity or integrity metadata",
            Some(artifact.id),
            None,
        ));
    }
    let mirror_id =
        homeboy_agents::agent_task_lifecycle::controller_projection_artifact_id(&artifact.id);
    if let Some(mirror) = store.get_artifact(&mirror_id)? {
        let mirror_lineage = &mirror.metadata_json["agent_task"];
        if mirror.run_id == artifact.run_id
            && mirror.kind == artifact.kind
            && mirror.artifact_type == "file"
            && mirror.sha256.as_deref() == sha256
            && mirror.size_bytes == size
            && mirror_lineage["task_id"].as_str() == task_id
            && mirror_lineage["logical_artifact_id"].as_str() == logical_id
            && matches!(
                mirror_lineage["projection"].as_str(),
                Some("runner_mirrored" | "controller_finalized")
            )
        {
            return Ok(mirror);
        }
        return Err(Error::validation_invalid_argument(
            "artifact.provenance",
            "terminal agent-task artifact conflicts with its controller mirror",
            Some(artifact.id),
            None,
        ));
    }

    let path = download(&artifact.path).map_err(|source_error| {
        Error::new(
            ErrorCode::RunnerLabTransportFailure,
            format!(
                "could not retrieve terminal agent-task artifact '{}': {}",
                artifact.id, source_error.message
            ),
            json!({
                "stage": "terminal_projection",
                "gate_disposition": "unavailable",
                "runner_id": source.runner_id,
                "run_id": artifact.run_id,
                "artifact_id": artifact.id,
            }),
        )
        .with_retryable(true)
    })?;
    let mut metadata = artifact.metadata_json;
    metadata["agent_task"]["projection"] = json!("runner_mirrored");
    store.record_verified_artifact_with_id(
        &artifact.run_id,
        &artifact.kind,
        path,
        &mirror_id,
        size,
        sha256,
        metadata,
    )
}

fn validate_controller_artifact_bytes(artifact: &ArtifactRecord) -> Result<()> {
    if !matches!(artifact.artifact_type.as_str(), "file" | "directory") {
        return Err(Error::validation_invalid_argument(
            "artifact.type",
            "terminal artifact must be a controller-owned file or directory",
            Some(artifact.id.clone()),
            None,
        ));
    }
    // Directory publications carry a tree hash, not a file byte length.
    // Classify them using the same tree checksum contract as publication.
    if artifact.artifact_type == "directory" {
        return match homeboy_core::artifact_links::classify_retained_artifact_availability(
            artifact,
        )? {
            homeboy_core::artifact_links::RetainedArtifactAvailability::Available { .. } => Ok(()),
            availability => Err(Error::validation_invalid_argument(
                "artifact.sha256",
                format!("controller directory evidence is unavailable: {availability:?}"),
                Some(artifact.id.clone()),
                None,
            )),
        };
    }
    let expected_size = artifact.size_bytes.ok_or_else(|| {
        Error::validation_invalid_argument(
            "artifact.size_bytes",
            "terminal artifact is missing controller size metadata",
            Some(artifact.id.clone()),
            None,
        )
    })?;
    if artifact
        .sha256
        .as_deref()
        .filter(|sha| !sha.is_empty())
        .is_none()
    {
        return Err(Error::validation_invalid_argument(
            "artifact.sha256",
            "terminal artifact is missing controller checksum metadata",
            Some(artifact.id.clone()),
            None,
        ));
    }
    let path = std::path::Path::new(&artifact.path);
    let size_matches = std::fs::metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .and_then(|metadata| i64::try_from(metadata.len()).ok())
        == Some(expected_size);
    if !size_matches {
        return Err(Error::validation_invalid_argument(
            "artifact.size_bytes",
            "terminal artifact bytes are missing or do not match controller metadata",
            Some(artifact.id.clone()),
            None,
        ));
    }
    match homeboy_core::artifact_links::classify_retained_artifact_availability(artifact)? {
        homeboy_core::artifact_links::RetainedArtifactAvailability::Available { .. } => Ok(()),
        homeboy_core::artifact_links::RetainedArtifactAvailability::Missing { reason } => {
            Err(Error::validation_invalid_argument(
                "artifact.path",
                reason,
                Some(artifact.id.clone()),
                None,
            ))
        }
        homeboy_core::artifact_links::RetainedArtifactAvailability::ChecksumMismatch { .. } => {
            Err(Error::validation_invalid_argument(
                "artifact.sha256",
                "terminal artifact bytes do not match controller checksum metadata",
                Some(artifact.id.clone()),
                None,
            ))
        }
    }
}

/// Takes the caller's roots because the evidence this mirrors describes the run
/// whose lease the caller is already holding. Resolving a second set here let
/// the lease live in one installation and its evidence land in another (#7505).
pub(crate) fn mirror_daemon_evidence(
    request: MirrorEvidenceRequest<'_>,
    roots: &homeboy_core::paths::PathRoots,
) -> Result<Option<MirroredDaemonEvidence>> {
    validate_terminal_result(request.job, request.events, request.result, "direct-daemon")?;
    let store = ObservationStore::open_initialized_in_roots(roots)?;
    let local_job_run = mirror_job_run_request(&store, request)?;
    let result = (|| {
        let remote_runs = mirror_remote_observation_runs(
            &store,
            request.runner,
            request.job,
            request.result,
            controller_owned_run_id(request),
            request.notification_route,
        )?;
        let patch = mirrored_patch_result(
            &store,
            request.runner,
            request.job,
            request.result.get("patch"),
        )?;
        let mut runs = if remote_runs.is_empty() {
            vec![local_job_run.run.clone()]
        } else {
            remote_runs
        };
        if request.job.status == JobStatus::Failed
            && !runs.iter().any(|run| run.id == local_job_run.run.id)
        {
            // Remote observations describe workload output; retain the local
            // runner-exec record that owns terminal command diagnostics.
            runs.push(local_job_run.run.clone());
        }
        let runs = runs
            .into_iter()
            .map(|run| attach_controller_failure_artifact_refs(&store, run))
            .collect::<Result<Vec<_>>>()?;
        let primary_run = primary_mirrored_run(&runs).unwrap_or_else(|| runs[0].clone());
        Ok(Some(MirroredDaemonEvidence {
            run: primary_run,
            runs,
            patch,
        }))
    })();
    if result.is_err() {
        discard_owned_synthetic_run(&store, &local_job_run);
    }
    result
}

pub(crate) fn mirror_daemon_job_progress_with_ownership(
    runner: &Runner,
    cwd: &str,
    command: &[String],
    job: &Job,
    events: &[JobEvent],
    run_id: Option<&str>,
    run_ownership: MirrorRunOwnership,
) -> Result<RunRecord> {
    let store = ObservationStore::open_initialized()?;
    let result = json!({});
    let mut request =
        MirrorEvidenceRequest::new(runner, cwd, command, job, events, &result, run_id, None);
    request.run_ownership = run_ownership;
    mirror_job_run_request(&store, request).map(|run| run.run)
}

/// Records that the controller can no longer observe an accepted runner job.
/// The remote job may still exist, but the controller-side lifecycle is terminal
/// and includes the polling diagnostic instead of leaving a stale running mirror.
pub fn terminalize_mirrored_daemon_job(
    runner: &Runner,
    cwd: &str,
    command: &[String],
    job: &Job,
    run_id: Option<&str>,
    diagnostic: &Value,
) -> Result<RunRecord> {
    let store = ObservationStore::open_initialized()?;
    let mut terminal_job = job.clone();
    terminal_job.status = JobStatus::Failed;
    terminal_job.finished_at_ms = Some(terminal_job.updated_at_ms.max(terminal_job.created_at_ms));
    let run = mirror_job_run_request(
        &store,
        MirrorEvidenceRequest::new(
            runner,
            cwd,
            command,
            &terminal_job,
            &[],
            &json!({}),
            run_id,
            None,
        ),
    )?;
    let mut metadata = run.metadata_json.clone();
    metadata["lab"]["controller_terminal"] = json!({
        "status": "failed",
        "reason": "runner_job_unobservable",
        "diagnostic": diagnostic,
    });
    store.finish_run(&run.id, RunStatus::Fail, Some(metadata))
}

pub fn refresh_mirrored_daemon_evidence(
    store: &ObservationStore,
    run: &RunRecord,
) -> Result<homeboy_core::observation::runs_service::runner_evidence::MirroredRunRefresh> {
    use homeboy_core::observation::runs_service::runner_evidence::MirroredRunRefresh;
    let Some((runner_id, job_id)) = mirrored_runner_job_identity(run) else {
        return Ok(MirroredRunRefresh {
            run: run.clone(),
            job: None,
            events_pending: false,
            runs: Vec::new(),
        });
    };
    let runner = load(&runner_id)?;
    let after = mirrored_last_sequence(run);
    let snapshot = runner_job_log_snapshot_with_owner_recovery_with(
        &runner_id,
        &job_id,
        || incremental_job_snapshot(&job_id, after, |path| daemon_api_get(&runner_id, path)),
        |runner_id| {
            crate::connection::ensure_transport(
                runner_id,
                crate::connection::TransportLifetime::Temporary,
            )
        },
        |session, id| {
            incremental_job_snapshot(id, after, |path| {
                crate::execution::daemon_api_get_for_session(session, path)
            })
        },
        crate::connection::close_transport,
    )?;
    refresh_snapshot(store, run, &runner, snapshot)
}

fn mirrored_last_sequence(run: &RunRecord) -> u64 {
    run.metadata_json
        .pointer("/lab/last_sequence")
        .and_then(Value::as_u64)
        .or_else(|| {
            run.metadata_json
                .pointer("/lab/remote_events")
                .and_then(Value::as_array)
                .and_then(|events| events.last())
                .and_then(|event| event.get("sequence"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0)
}

pub(super) fn refresh_snapshot(
    store: &ObservationStore,
    run: &RunRecord,
    runner: &Runner,
    snapshot: (RunnerJobLogSnapshot, bool),
) -> Result<homeboy_core::observation::runs_service::runner_evidence::MirroredRunRefresh> {
    use homeboy_core::observation::runs_service::runner_evidence::MirroredRunRefresh;
    let run_id = run.id.as_str();
    let after = mirrored_last_sequence(run);
    let (snapshot, events_pending) = snapshot;
    let remote_job = snapshot.job.clone();
    let RunnerJobLogSnapshot {
        mut job,
        events: new_events,
    } = snapshot;
    if events_pending && job.status.is_terminal() {
        job.status = JobStatus::Running;
        job.finished_at_ms = None;
    }
    let next = new_events.last().map_or(after, |event| event.sequence);
    let count = run
        .metadata_json
        .pointer("/lab/remote_event_count")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + new_events.len() as u64;
    let mut events: Vec<JobEvent> = run
        .metadata_json
        .pointer("/lab/remote_events")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    events.extend(new_events);
    let result = result_event_data(&events).unwrap_or_else(|| json!({}));
    let cwd = run.cwd.as_deref().unwrap_or("");
    let command = run
        .command
        .as_ref()
        .map(|command| vec![command.clone()])
        .unwrap_or_default();
    let mut request = MirrorEvidenceRequest::new(
        runner,
        cwd,
        &command,
        &job,
        &events,
        &result,
        Some(run_id),
        None,
    );
    request.existing = Some(run);
    request.cursor = Some((next, count));
    let runs = refresh_mirrored_daemon_evidence_with(store, request)?.unwrap_or_default();
    let updated = runs
        .iter()
        .find(|row| row.id == run.id)
        .cloned()
        .unwrap_or_else(|| run.clone());
    Ok(MirroredRunRefresh {
        run: updated,
        job: Some(remote_job),
        events_pending,
        runs,
    })
}

pub(super) fn incremental_job_snapshot(
    job_id: &str,
    after: u64,
    mut get: impl FnMut(&str) -> Result<Value>,
) -> Result<(RunnerJobLogSnapshot, bool)> {
    let job_data = get(&format!("/jobs/{job_id}"))?;
    let job_body = canonical_daemon_body(&job_data, "daemon job response")?;
    let job: Job = serde_json::from_value(job_body["job"].clone())
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let data = get(&format!(
        "/jobs/{job_id}/watch?after_sequence={after}&limit={MIRRORED_REMOTE_EVENT_LIMIT}"
    ))?;
    let body = canonical_daemon_body(&data, "daemon job watch response")?;
    if !body["failure"].is_null() {
        return Err(Error::internal_unexpected(format!(
            "daemon watch failed: {}",
            body["failure"]
        )));
    }
    let mut event_values = body["events"].clone();
    if let Some(events) = event_values.as_array_mut() {
        for event in events {
            event["job_id"] = json!(job.id);
        }
    }
    let events = serde_json::from_value(event_values)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let events_pending = job.status.is_terminal() && body["terminal"] != true;
    Ok((RunnerJobLogSnapshot { job, events }, events_pending))
}

pub(super) fn refresh_mirrored_daemon_evidence_with(
    store: &ObservationStore,
    request: MirrorEvidenceRequest<'_>,
) -> Result<Option<Vec<RunRecord>>> {
    let local_job_run = mirror_job_run_request(store, request)?;
    let result = (|| {
        let remote_runs = mirror_remote_observation_runs(
            store,
            request.runner,
            request.job,
            request.result,
            controller_owned_run_id(request),
            request.notification_route,
        )?;
        let mut runs = if remote_runs.is_empty() {
            vec![local_job_run.run.clone()]
        } else {
            remote_runs
        };
        if (request.job.status == JobStatus::Failed || request.existing.is_some())
            && !runs.iter().any(|run| run.id == local_job_run.run.id)
        {
            runs.push(local_job_run.run.clone());
        }
        Ok(Some(
            runs.into_iter()
                .map(|run| attach_controller_failure_artifact_refs(store, run))
                .collect::<Result<Vec<_>>>()?,
        ))
    })();
    if result.is_err() {
        discard_owned_synthetic_run(store, &local_job_run);
    }
    result
}

pub fn mirror_connected_runner_run(run_id: &str) -> Result<Option<RunRecord>> {
    let store = ObservationStore::open_initialized()?;
    if let Some(owner) = store.get_run(run_id)? {
        if controller_owns_observation(&owner) {
            return Ok(Some(owner));
        }
    }
    for report in super::super::connection::statuses()? {
        if !report.connected {
            continue;
        }
        let runner_id = report.runner_id;
        let runner = load(&runner_id)?;
        let Ok(data) = daemon_api_get(
            &runner_id,
            &format!("/runs/{}", encode_uri_component(run_id)),
        ) else {
            continue;
        };
        let body = canonical_daemon_body(&data, "runner run detail response")?;
        let Some(detail) = body.get("run") else {
            continue;
        };
        let run = remote_detail_to_run_record(detail, &runner, None)?;
        import_run_if_absent(&store, &run)?;
        for artifact in remote_detail_artifacts(detail, &runner, &run.id)? {
            import_mirrored_artifact(&store, &artifact)?;
        }
        return store.get_run(&run.id);
    }
    Ok(None)
}

pub fn runner_job_log_snapshot(runner_id: &str, job_id: &str) -> Result<RunnerJobLogSnapshot> {
    Ok(RunnerJobLogSnapshot {
        job: fetch_daemon_job(runner_id, job_id)?,
        events: fetch_daemon_events(runner_id, job_id)?,
    })
}

/// Redacted output tails of a runner exec job that is still running on the
/// runner's daemon. `None` when the daemon holds no live output for it: the
/// job finished (its result event then carries the output) or never spawned.
pub fn runner_job_live_output(
    runner_id: &str,
    job_id: &str,
) -> Result<Option<RunnerJobLiveOutput>> {
    let data = daemon_api_get(runner_id, &format!("/jobs/{job_id}/output"))?;
    let body = canonical_daemon_body(&data, "daemon job output response")?;
    serde_json::from_value(body["live_output"].clone()).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("parse daemon job output".to_string()),
        )
    })
}

/// Keep the routing transaction independent from its direct-SSH transport so
/// the exact owner selection remains deterministic and testable.
pub(super) fn runner_job_log_snapshot_with_owner_recovery_with<
    Owner,
    SnapshotValue,
    Current,
    Reconnect,
    Snapshot,
    Close,
>(
    runner_id: &str,
    job_id: &str,
    current: Current,
    reconnect: Reconnect,
    snapshot: Snapshot,
    close: Close,
) -> Result<SnapshotValue>
where
    Current: FnOnce() -> Result<SnapshotValue>,
    Reconnect: FnOnce(&str) -> Result<Owner>,
    Snapshot: FnOnce(&Owner, &str) -> Result<SnapshotValue>,
    Close: FnOnce(&Owner),
{
    match current() {
        Ok(snapshot) => Ok(snapshot),
        Err(_) => {
            let owner = reconnect(runner_id)?;
            let recovered = snapshot(&owner, job_id);
            close(&owner);
            recovered
        }
    }
}

pub fn runner_job_log_snapshot_for_session(
    session: &crate::RunnerSession,
    job_id: &str,
) -> Result<RunnerJobLogSnapshot> {
    let job_data =
        crate::execution::daemon_api_get_for_session(session, &format!("/jobs/{job_id}"))?;
    let events_data =
        crate::execution::daemon_api_get_for_session(session, &format!("/jobs/{job_id}/events"))?;
    let job_body = canonical_daemon_body(&job_data, "daemon job response")?;
    let events_body = canonical_daemon_body(&events_data, "daemon job events response")?;
    Ok(RunnerJobLogSnapshot {
        job: serde_json::from_value(job_body["job"].clone()).map_err(|error| {
            Error::internal_json(error.to_string(), Some("parse daemon job".to_string()))
        })?,
        events: serde_json::from_value(events_body["events"].clone()).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("parse daemon job events".to_string()),
            )
        })?,
    })
}

/// Read both job resources under one absolute recovery-owner deadline.
pub fn runner_job_log_snapshot_for_session_until(
    session: &crate::RunnerSession,
    job_id: &str,
    deadline: Instant,
) -> Result<RunnerJobLogSnapshot> {
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "recovery_budget",
                    "runner-exec recovery owner deadline expired",
                    None,
                    None,
                )
            })
    };
    let job_data = crate::execution::daemon_api_get_for_session_with_timeout(
        session,
        &format!("/jobs/{job_id}"),
        remaining()?,
    )?;
    let events_data = crate::execution::daemon_api_get_for_session_with_timeout(
        session,
        &format!("/jobs/{job_id}/events"),
        remaining()?,
    )?;
    let job_body = canonical_daemon_body(&job_data, "daemon job response")?;
    let events_body = canonical_daemon_body(&events_data, "daemon job events response")?;
    Ok(RunnerJobLogSnapshot {
        job: serde_json::from_value(job_body["job"].clone()).map_err(|error| {
            Error::internal_json(error.to_string(), Some("parse daemon job".to_string()))
        })?,
        events: serde_json::from_value(events_body["events"].clone()).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("parse daemon job events".to_string()),
            )
        })?,
    })
}

pub fn mirrored_runner_job_identity(run: &RunRecord) -> Option<(String, String)> {
    let lab_identity = || {
        let lab = run.metadata_json.get("lab")?;
        Some((
            lab.pointer("/runner/id")
                .or_else(|| lab.get("runner_id"))
                .and_then(Value::as_str)?,
            lab.pointer("/remote_job/id")
                .or_else(|| lab.get("remote_job_id"))
                .and_then(Value::as_str)?,
        ))
    };
    let execution_identity = || {
        let record = run.metadata_json.get("runner_execution_record")?;
        Some((
            record.get("runner_id").and_then(Value::as_str)?,
            record
                .get("job_id")
                .or_else(|| record.get("execution_id"))
                .and_then(Value::as_str)?,
        ))
    };
    lab_identity()
        .or_else(execution_identity)
        .map(|(runner_id, job_id)| (runner_id.to_string(), job_id.to_string()))
}

fn fetch_daemon_job(runner_id: &str, job_id: &str) -> Result<Job> {
    let data = daemon_api_get(runner_id, &format!("/jobs/{job_id}"))?;
    let body = canonical_daemon_body(&data, "daemon job response")?;
    serde_json::from_value(body["job"].clone())
        .map_err(|err| Error::internal_json(err.to_string(), Some("parse daemon job".to_string())))
}

fn fetch_daemon_events(runner_id: &str, job_id: &str) -> Result<Vec<JobEvent>> {
    let data = daemon_api_get(runner_id, &format!("/jobs/{job_id}/events"))?;
    let body = canonical_daemon_body(&data, "daemon job events response")?;
    serde_json::from_value(body["events"].clone()).map_err(|err| {
        Error::internal_json(err.to_string(), Some("parse daemon job events".to_string()))
    })
}

pub(super) fn mirrored_patch_result(
    store: &ObservationStore,
    runner: &Runner,
    job: &Job,
    patch: Option<&Value>,
) -> Result<Option<Value>> {
    let Some(patch) = patch.filter(|patch| !patch.is_null()) else {
        return Ok(None);
    };
    let Some(artifact_id) = patch.get("patch_artifact_id").and_then(Value::as_str) else {
        return Ok(Some(patch.clone()));
    };
    if artifact_id.is_empty() {
        return Ok(Some(patch.clone()));
    }

    let artifact = store
        .get_artifact(artifact_id)?
        .ok_or_else(|| {
            Error::internal_unexpected(format!(
                "runner capture-patch artifact {artifact_id} was reported by job '{}', but no controller-owned artifact record is available",
                job.id
            ))
        })?;
    let advertised = job
        .artifacts
        .iter()
        .any(|candidate| candidate.id == artifact_id);
    let owned_by_job = store.get_run(&artifact.run_id)?.is_some_and(|run| {
        run.metadata_json
            .pointer("/lab/runner/id")
            .or_else(|| run.metadata_json.pointer("/lab/runner_id"))
            .and_then(Value::as_str)
            == Some(runner.id.as_str())
            && run
                .metadata_json
                .pointer("/lab/remote_job/id")
                .or_else(|| run.metadata_json.pointer("/lab/remote_job_id"))
                .and_then(Value::as_str)
                == Some(job.id.to_string().as_str())
    });
    if !advertised || !owned_by_job || artifact.artifact_type != "file" {
        return Err(Error::validation_invalid_argument(
            "patch.patch_artifact_id",
            "patch artifact must be a controller-owned local file advertised by this exact runner job",
            Some(artifact_id.to_string()),
            None,
        ));
    }

    let mut patched = patch.clone();
    if let Some(object) = patched.as_object_mut() {
        object.insert(
            "patch_artifact_path".to_string(),
            Value::String(artifact.path),
        );
    }
    Ok(Some(patched))
}

pub(super) fn mirror_job_run_request(
    store: &ObservationStore,
    request: MirrorEvidenceRequest<'_>,
) -> Result<MirroredJobRun> {
    let mirrored = mirror_job_run_record(store, request)?;
    // Timing is secondary evidence; the mirrored run stands without it.
    if let Err(error) = store.record_runner_phase_spans(
        &mirrored.run.id,
        &request.job.id.to_string(),
        request.events,
    ) {
        homeboy_core::log_status!("observe", "runner timing import failed: {}", error);
    }
    Ok(mirrored)
}

fn mirror_job_run_record(
    store: &ObservationStore,
    request: MirrorEvidenceRequest<'_>,
) -> Result<MirroredJobRun> {
    let MirrorEvidenceRequest {
        runner,
        cwd,
        command,
        job,
        events,
        result,
        run_id,
        run_ownership,
        notification_route,
        ..
    } = request;
    let inferred_label = runner_exec_run_label(command);
    let synthetic_token = if run_id.is_none() {
        let synthetic_id = local_job_run_id(&runner.id, &job.id.to_string(), &inferred_label);
        store
            .get_run(&synthetic_id)?
            .and_then(|run| {
                run.metadata_json
                    .pointer("/lab/synthetic_publication_token")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| Uuid::new_v4().to_string())
    } else {
        String::new()
    };
    let agent_task_lifecycle_event = agent_task_run_plan_lifecycle_event_from_value(result)
        .or_else(|| agent_task_run_plan_lifecycle_event_from_job_events(Some(events)))
        .and_then(|event| serde_json::to_value(event).ok());
    let mut lab = json!({
        "runner": runner_metadata(runner),
        "remote_job": job,
        // Events can contain streamed executor output. Keep recent lifecycle
        // evidence in the run row; full runner logs remain retrievable from
        // the daemon and artifact references remain in the job/result summary.
        "remote_events": bounded_remote_events(events),
        "remote_event_count": events.len(),
        "result_summary": result_summary(result),
        "source_snapshot": source_snapshot_from_result(result),
        "run_label": inferred_label,
        "explicit_run_id": run_id,
        "result_availability": result_availability_metadata(job),
    });
    if let Some((sequence, count)) = request.cursor {
        lab["last_sequence"] = json!(sequence);
        lab["remote_event_count"] = json!(count);
        if let Some(previous) = request
            .existing
            .and_then(|run| run.metadata_json.get("lab"))
        {
            if result.as_object().is_some_and(|result| result.is_empty()) {
                for key in [
                    "result_summary",
                    "source_snapshot",
                    "agent_task_lifecycle_event",
                    "failure",
                ] {
                    if let Some(value) = previous.get(key) {
                        lab[key] = value.clone();
                    }
                }
            }
        }
    }
    if let Some(failure) = runner_failure_projection(runner, job, result) {
        lab["failure"] = failure;
    }
    if let Some(event) = agent_task_lifecycle_event {
        lab["agent_task_lifecycle_event"] = event;
    }
    if run_id.is_none() {
        lab["synthetic_publication_token"] = Value::String(synthetic_token.clone());
    }
    // Every runner-controlled value crosses this boundary through recursive
    // redaction; numeric/status provenance remains typed and intact.
    lab = homeboy_core::redaction::redact_json(&lab);
    if run_id.is_none() {
        // Controller-generated ownership capability, never runner input.
        lab["synthetic_publication_token"] = Value::String(synthetic_token.clone());
    }
    if let Some(existing) = request.existing {
        let mut metadata = existing.metadata_json.clone();
        metadata["lab"] = lab;
        if let Some(route) = notification_route {
            route.insert_into_metadata(&mut metadata);
        }
        let mut run = if metadata == existing.metadata_json {
            existing.clone()
        } else {
            store.update_run_metadata(&existing.id, metadata)?
        };
        if !controller_owns_observation(existing)
            && job.status.is_terminal()
            && existing.status == "running"
        {
            run = store.finish_run(
                &existing.id,
                RunStatus::from_label(job_status_as_run_status(job.status)).expect("mapped status"),
                Some(run.metadata_json),
            )?;
        }
        // Controller-owned rows are settled by the shared reconciler, not by
        // runner metadata publication.
        return Ok(MirroredJobRun {
            run,
            synthetic_ownership: None,
        });
    }
    if let Some(run_id) = run_id {
        let run_ownership = if run_ownership == MirrorRunOwnership::Inferred
            && store
                .get_run(run_id)?
                .is_some_and(|run| run.metadata_json.get("agent_task_run").is_some())
        {
            MirrorRunOwnership::AgentTask
        } else {
            run_ownership
        };
        if run_ownership == MirrorRunOwnership::GenericRunnerExec {
            let mut metadata_json = store
                .get_run(run_id)?
                .ok_or_else(|| {
                    Error::internal_unexpected(format!(
                        "controller-owned generic runner-exec run {run_id} disappeared while mirroring Lab evidence"
                    ))
                })?
                .metadata_json;
            metadata_json["lab"] = lab;
            if let Some(notification_route) = notification_route {
                notification_route.insert_into_metadata(&mut metadata_json);
            }
            return store
                .update_run_metadata(run_id, metadata_json)
                .map(|run| MirroredJobRun {
                    run,
                    synthetic_ownership: None,
                });
        }
        if run_ownership == MirrorRunOwnership::AgentTask {
            let existing = store.get_run(run_id)?.ok_or_else(|| {
                Error::internal_unexpected(format!(
                    "controller-owned agent-task run {run_id} disappeared while mirroring Lab evidence"
                ))
            })?;
            if existing.metadata_json.get("agent_task_run").is_none() {
                return Err(Error::internal_unexpected(format!(
                    "controller-owned agent-task run {run_id} lost agent_task_run metadata before Lab evidence mirroring"
                )));
            }
            let lifecycle_store = match store.roots() {
                Some(roots) => homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::new(
                    roots.clone(),
                ),
                None => {
                    homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment(
                    )?
                }
            };
            lifecycle_store.record_detached_lab_run(
                homeboy_agents::agent_task_lifecycle::DetachedLabRunRecord {
                    run_id,
                    runner_id: &runner.id,
                    runner_job_id: &job.id.to_string(),
                    remote_workspace: cwd,
                    remote_command: command,
                },
            )?;
            let mut metadata_json = store
                .get_run(run_id)?
                .ok_or_else(|| {
                    Error::internal_unexpected(format!(
                        "agent-task run {run_id} disappeared while mirroring Lab evidence"
                    ))
                })?
                .metadata_json;
            metadata_json["lab"] = lab;
            if let Some(notification_route) = notification_route {
                notification_route.insert_into_metadata(&mut metadata_json);
            }
            return store
                .update_run_metadata(run_id, metadata_json)
                .map(|run| MirroredJobRun {
                    run,
                    synthetic_ownership: None,
                });
        }
    }
    let run = RunRecord {
        id: run_id
            .map(str::to_string)
            .unwrap_or_else(|| local_job_run_id(&runner.id, &job.id.to_string(), &inferred_label)),
        kind: "runner-exec".to_string(),
        component_id: None,
        started_at: ms_to_rfc3339(job.started_at_ms.unwrap_or(job.created_at_ms)),
        finished_at: job.finished_at_ms.map(ms_to_rfc3339),
        status: job_status_as_run_status(job.status).to_string(),
        command: Some(redact_argv_shell_display(command)),
        cwd: Some(cwd.to_string()),
        homeboy_version: result
            .pointer("/data/execution_record/orchestration_provenance/job_command_binary/version")
            .or_else(|| {
                result.pointer(
                    "/data/execution_record/orchestration_provenance/configured_job_binary/version",
                )
            })
            .and_then(Value::as_str)
            .map(str::to_string),
        git_sha: None,
        rig_id: None,
        metadata_json: json!({
            "exit_code": runner_terminal_exit_code(job, result),
            "lab": lab,
        }),
    };
    let mut run = run;
    if let Some(notification_route) = notification_route {
        notification_route.insert_into_metadata(&mut run.metadata_json);
    }
    let synthetic_ownership = if run_id.is_none() {
        let inserted = store.import_synthetic_run(&run, &synthetic_token)?;
        if !inserted {
            // A progress mirror owns the same deterministic synthetic ID. The
            // terminal guard keeps a delayed pending poll from replacing a
            // settled observation while recording the latest observed phase.
            store.upsert_imported_run_preserving_terminal(&run)?;
        }
        inserted.then(|| SyntheticRunOwnership {
            run_id: run.id.clone(),
            publication_token: synthetic_token,
        })
    } else {
        import_run_if_absent(store, &run)?;
        None
    };
    store
        .get_run(&run.id)?
        .map(|run| MirroredJobRun {
            run,
            synthetic_ownership,
        })
        .ok_or_else(|| {
            Error::internal_unexpected(format!(
                "mirrored runner run {} but could not read it back",
                run.id
            ))
        })
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "keeps existing evidence fixtures focused"
)]
pub(super) fn mirror_job_run(
    store: &ObservationStore,
    runner: &Runner,
    cwd: &str,
    command: &[String],
    job: &Job,
    events: &[JobEvent],
    result: &Value,
    run_id: Option<&str>,
    notification_route: Option<&NotificationRoute>,
) -> Result<MirroredJobRun> {
    mirror_job_run_request(
        store,
        MirrorEvidenceRequest::new(
            runner,
            cwd,
            command,
            job,
            events,
            result,
            run_id,
            notification_route,
        ),
    )
}

fn validate_terminal_result(
    job: &Job,
    events: &[JobEvent],
    result: &Value,
    transport: &str,
) -> Result<()> {
    if !job.status.is_terminal() {
        return Ok(());
    }
    // A job the daemon settled without a result (for example after a dead
    // daemon lease) carries its cause on the job or in its last error event,
    // not in the payload (#18109, #21039).
    if result.as_object().is_some_and(|result| result.is_empty()) {
        let recorded_failure = || {
            events
                .iter()
                .rev()
                .find(|event| job.status == JobStatus::Failed && event.kind == JobEventKind::Error)
                .and_then(|event| event.message.as_deref())
        };
        if let Some(reason) = job.stale_reason.as_deref().or_else(recorded_failure) {
            let mut error = Error::new(
                homeboy_core::error::ErrorCode::RunnerJobLost,
                format!(
                    "runner job `{}` {} on {transport} without a result: {reason}",
                    job.id,
                    job.status.as_str(),
                ),
                serde_json::json!({ "job_id": job.id, "stale_reason": job.stale_reason }),
            );
            // A stale job lost its daemon; the caller's input was fine and the
            // job may be resubmitted to the successor. Any other recorded
            // failure may be the job's own, so it is not replayed.
            error.retryable = Some(job.stale_reason.is_some());
            return Err(error);
        }
    }
    serde_json::from_value::<homeboy_core::api_jobs::RemoteRunnerTerminalResult>(result.clone())
        .map_err(|error| {
            Error::validation_invalid_argument(
                "result",
                format!(
                    "runner job `{}` has a malformed terminal result on {transport}; schema=RemoteRunnerTerminalResult; payload={}: {error}",
                    job.id,
                    bounded_result_payload(result),
                ),
                None,
                None,
            )
        })
        .and_then(|terminal| match terminal {
            homeboy_core::api_jobs::RemoteRunnerTerminalResult::Completed(_) => Ok(()),
            homeboy_core::api_jobs::RemoteRunnerTerminalResult::PreSpawnFailure(failure) => {
                Err(Error::validation_invalid_argument(
                    "runner",
                    format!(
                        "runner job `{}` failed before spawn on {transport}: {}",
                        job.id,
                        failure.reason(),
                    ),
                    None,
                    None,
                )
                .with_retryable(failure.retryable()))
            }
        })
}

#[cfg(test)]
mod terminal_result_tests {
    use super::*;

    #[test]
    fn controller_classifies_reservation_expiry_as_retryable_pre_spawn_failure() {
        let mut job: Job = serde_json::from_value(json!({
            "id": "3a0228de-6dac-4c38-854c-9b97ed838223",
            "operation": "runner-exec",
            "event_count": 0,
            "status": "failed",
            "created_at_ms": 0,
            "updated_at_ms": 0
        }))
        .expect("job fixture");
        let mut payload = json!({
            "reason": "local_child_reservation_expired",
            "reservation_expires_at_ms": 1794449078922_u64,
            "reservation_id": "bc9a7c9e-0000-0000-0000-000000000000",
            "retryable": true,
            "status": "failed"
        });
        let error = validate_terminal_result(&job, &[], &payload, "direct-daemon").unwrap_err();
        assert_eq!(error.retryable, Some(true));
        assert!(error.message.contains("failed before spawn"));
        assert!(error.message.contains("local_child_reservation_expired"));
        assert!(!error.message.contains("malformed"));

        payload["retryable"] = json!(false);
        assert_eq!(
            validate_terminal_result(&job, &[], &payload, "direct-daemon")
                .unwrap_err()
                .retryable,
            Some(false)
        );
        let malformed =
            validate_terminal_result(&job, &[], &json!({"status": "failed"}), "direct-daemon")
                .unwrap_err();
        assert!(malformed.message.contains("malformed terminal result"));
        assert_ne!(malformed.retryable, Some(true));
        assert!(
            validate_terminal_result(&job, &[], &json!({"exit_code": 1}), "direct-daemon").is_ok()
        );
        let cause = "local child exited without a worker to collect its result";
        let events: Vec<JobEvent> = serde_json::from_value(json!([
            {"sequence": 1, "job_id": job.id, "kind": "error", "timestamp_ms": 0, "message": cause},
            {"sequence": 2, "job_id": job.id, "kind": "stdout", "timestamp_ms": 0, "message": "late"},
        ]))
        .expect("event fixtures");
        let failed =
            validate_terminal_result(&job, &events, &json!({}), "direct-daemon").unwrap_err();
        assert!(failed.message.contains(cause), "{}", failed.message);
        assert!(!failed.message.contains("malformed"));
        assert_eq!(failed.code.as_str(), "runner.job_lost");
        assert_eq!(failed.retryable, Some(false));
        let malformed =
            validate_terminal_result(&job, &events, &json!({"status": "failed"}), "direct-daemon")
                .unwrap_err();
        assert!(malformed.message.contains("malformed terminal result"));
        job.stale_reason = Some("daemon lease owner process was not running".into());
        let settled = validate_terminal_result(&job, &[], &json!({}), "direct-daemon").unwrap_err();
        assert!(settled
            .message
            .contains("daemon lease owner process was not running"));
        assert!(!settled.message.contains("malformed"));
        assert_eq!(settled.code.as_str(), "runner.job_lost");
        assert_eq!(settled.retryable, Some(true));
        job.status = JobStatus::Queued;
        assert!(validate_terminal_result(&job, &[], &json!({}), "direct-daemon").is_ok());
    }
}

fn result_availability_metadata(job: &Job) -> Value {
    if job.status.is_terminal() {
        json!({ "state": "terminal" })
    } else {
        json!({
            "state": "pending",
            "last_observed_phase": job.status,
            "next_poll_action": "refresh_mirrored_daemon_evidence",
        })
    }
}

fn bounded_result_payload(result: &Value) -> String {
    let payload = homeboy_core::redaction::redact_json(result);
    let payload =
        serde_json::to_string(&payload).unwrap_or_else(|_| "<unserializable>".to_string());
    const LIMIT: usize = 512;
    let mut characters = payload.chars();
    let bounded = characters.by_ref().take(LIMIT).collect::<String>();
    if characters.next().is_some() {
        format!("{bounded}...")
    } else {
        bounded
    }
}

pub(super) fn bounded_remote_events(events: &[JobEvent]) -> Vec<Value> {
    events
        .iter()
        .rev()
        .take(MIRRORED_REMOTE_EVENT_LIMIT)
        .rev()
        .map(|event| {
            json!({
                "sequence": event.sequence,
                "job_id": event.job_id,
                "kind": event.kind,
                "timestamp_ms": event.timestamp_ms,
                "message": event.message.as_deref().map(|message| {
                    message
                        .chars()
                        .take(MIRRORED_REMOTE_EVENT_MESSAGE_LIMIT)
                        .collect::<String>()
                }),
            })
        })
        .collect()
}

/// Preserve the terminal diagnosis the runner already emitted without copying
/// its unbounded event stream into the controller-owned observation row.
fn runner_failure_projection(runner: &Runner, job: &Job, result: &Value) -> Option<Value> {
    let exit_code = runner_terminal_exit_code(job, result)?;
    if exit_code == 0 {
        return None;
    }
    // Hash exactly the original terminal stream bytes; display only its
    // recursively redacted bounded tail so the digest remains reproducible.
    let stderr_original = result
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let stderr = homeboy_core::redaction::redact_string(stderr_original);
    let error = [
        result.get("error"),
        result.pointer("/data/error"),
        result.pointer("/data/outcome/result/error"),
        result.pointer("/outcome/result/error"),
    ]
    .into_iter()
    .flatten()
    .find(|value| value.is_object())
    .map(homeboy_core::redaction::redact_json);
    let artifact_refs = [result.get("artifacts"), result.get("artifact_refs")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|artifact| {
            let id = artifact.get("id").and_then(Value::as_str)?;
            Some(json!({
                "id": id,
                "name": artifact.get("name"),
                "path": artifact.get("path"),
                "url": artifact.get("url"),
            }))
        })
        .collect::<Vec<_>>();
    Some(json!({
        "schema": "homeboy/runner-exec-failure-projection/v1",
        "failure_code": error.as_ref().and_then(|value| value.get("code")).cloned(),
        "message": error.as_ref().and_then(|value| value.get("message")).cloned()
            .or_else(|| result.get("error").filter(|value| value.is_string()).map(homeboy_core::redaction::redact_json)),
        "details": error.as_ref().and_then(|value| value.get("details")).cloned(),
        "phase": result.get("phase").cloned().or_else(|| result.pointer("/data/phase").cloned()),
        "exit_code": exit_code,
        "signal": result.get("signal").cloned(),
        "stderr_tail": stderr.chars().rev().take(4_096).collect::<String>().chars().rev().collect::<String>(),
        "stderr_sha256": format!("{:x}", Sha256::digest(stderr_original.as_bytes())),
        "runner_id": runner.id.clone(),
        "runner_job_id": job.id.to_string(),
        "runner_job_logs_command": format!("homeboy runner job logs {} {}", runner.id, job.id),
        "remote_command_result_command": format!("homeboy runner job logs {} {} --json", runner.id, job.id),
        "source_snapshot": job.source_snapshot.clone(),
        "path_materialization_plan": job.path_materialization_plan.clone(),
        "runner_job_projection": job.runner_job_projection.clone(),
        "execution_record": result.pointer("/data/execution_record").cloned(),
        "orchestration_provenance": result.pointer("/data/orchestration_provenance").cloned(),
        "artifact_refs": artifact_refs,
    }))
}

fn runner_terminal_exit_code(job: &Job, result: &Value) -> Option<i64> {
    result
        .get("exit_code")
        .and_then(Value::as_i64)
        .or((job.status == JobStatus::Failed).then_some(1))
}

/// Failure evidence never exposes a runner artifact token. Only artifacts the
/// controller already verified and persisted are made resolvable from evidence.
fn attach_controller_failure_artifact_refs(
    store: &ObservationStore,
    mut run: RunRecord,
) -> Result<RunRecord> {
    let Some(failure) = run.metadata_json.pointer_mut("/lab/failure") else {
        return Ok(run);
    };
    let artifacts = store.list_artifacts(&run.id)?;
    let refs = artifacts
        .into_iter()
        .filter_map(|artifact| {
            Some(json!({
                "id": artifact.id,
                "kind": artifact.kind,
                "path": format!("homeboy://run/{}/artifact/{}", run.id, artifact.id),
                "sha256": artifact.sha256?,
                "size_bytes": artifact.size_bytes?,
            }))
        })
        .collect::<Vec<_>>();
    failure["artifact_refs"] = Value::Array(refs);
    run = store.update_run_metadata(&run.id, run.metadata_json)?;
    Ok(run)
}

fn mirror_remote_observation_runs(
    store: &ObservationStore,
    runner: &Runner,
    job: &Job,
    result: &Value,
    controller_owned_run_id: Option<&str>,
    notification_route: Option<&NotificationRoute>,
) -> Result<Vec<RunRecord>> {
    let explicit_run_ids = explicit_observation_run_ids(result, job)
        .into_iter()
        .filter(|run_id| Some(run_id.as_str()) != controller_owned_run_id)
        .collect::<Vec<_>>();
    if !explicit_run_ids.is_empty() {
        return mirror_remote_observation_runs_by_id(
            store,
            runner,
            job,
            &explicit_run_ids,
            notification_route,
        );
    }

    // A timestamp window can contain unrelated concurrent runner work. Without
    // a result, artifact, or submitted durable-run reference, the job mirror is
    // the only evidence whose ownership is proven.
    Ok(Vec::new())
}

fn controller_owned_run_id(request: MirrorEvidenceRequest<'_>) -> Option<&str> {
    // An explicit request run ID is created and ownership-checked by the
    // controller before dispatch. It is never a runner observation to mirror.
    request.run_id
}

fn mirror_remote_observation_runs_by_id(
    store: &ObservationStore,
    runner: &Runner,
    job: &Job,
    run_ids: &[String],
    notification_route: Option<&NotificationRoute>,
) -> Result<Vec<RunRecord>> {
    mirror_remote_observation_runs_by_id_with(
        store,
        runner,
        job,
        run_ids,
        notification_route,
        |run_id| {
            let detail_data = daemon_api_get(
                &runner.id,
                &format!("/runs/{}", encode_uri_component(run_id)),
            )?;
            let detail_body = canonical_daemon_body(&detail_data, "runner run detail response")?;
            Ok(detail_body.get("run").cloned())
        },
    )
}

/// Project terminal runner observations and their artifacts into controller
/// storage before terminal command output can expose their references.
///
/// A runner result that declares an observation run ID has made that run part
/// of its reviewer-facing contract. Treating a missing `/runs/<id>` response as
/// optional leaves callers with URLs that only existed on the disconnected
/// runner, so reconciliation must fail closed instead.
pub(super) fn mirror_remote_observation_runs_by_id_with<F>(
    store: &ObservationStore,
    runner: &Runner,
    job: &Job,
    run_ids: &[String],
    notification_route: Option<&NotificationRoute>,
    fetch_detail: F,
) -> Result<Vec<RunRecord>>
where
    F: FnMut(&str) -> Result<Option<Value>>,
{
    mirror_remote_observation_runs_by_id_with_downloader(
        store,
        runner,
        job,
        run_ids,
        notification_route,
        fetch_detail,
        |path| {
            // Internal: mirroring reads these bytes once to build the local
            // record and never returns the path to an operator (#10585).
            Ok(super::download::download_remote_artifact_with_intent(
                path,
                None,
                RunnerDownloadIntent::InternalFetch,
            )?
            .output_path)
        },
    )
}

pub(super) fn mirror_remote_observation_runs_by_id_with_downloader<F, D>(
    store: &ObservationStore,
    runner: &Runner,
    job: &Job,
    run_ids: &[String],
    notification_route: Option<&NotificationRoute>,
    mut fetch_detail: F,
    mut download: D,
) -> Result<Vec<RunRecord>>
where
    F: FnMut(&str) -> Result<Option<Value>>,
    D: FnMut(&str) -> Result<std::path::PathBuf>,
{
    let mut mirrored = Vec::new();
    for run_id in run_ids {
        let detail = match fetch_detail(run_id) {
            Ok(Some(detail)) => detail,
            Ok(None) => return Err(missing_required_run_projection(runner, job, run_id, None)),
            Err(error) if missing_optional_run_projection(&error, run_id) => {
                return Err(missing_required_run_projection(
                    runner,
                    job,
                    run_id,
                    Some(error),
                ))
            }
            Err(error) => return Err(error),
        };
        let mut run = remote_detail_to_run_record(&detail, runner, Some(job))?;
        if let Some(owner) = store.get_run(&run.id)? {
            retain_controller_observation(&owner, Some(job))?;
        }
        if let Some(notification_route) = notification_route {
            notification_route.insert_into_metadata(&mut run.metadata_json);
        }
        let mut publications = Vec::new();
        for artifact in remote_detail_artifacts(&detail, runner, &run.id)? {
            match artifact.artifact_type.as_str() {
                "remote_file" => {
                    if artifact.size_bytes.is_none()
                        || artifact.sha256.as_deref().is_none_or(str::is_empty)
                    {
                        return Err(artifact_projection_error(
                            runner,
                            job,
                            run_id,
                            Error::validation_invalid_argument(
                                "artifact.provenance",
                                "declared terminal file artifact is missing required size_bytes or sha256 provenance",
                                Some(artifact.id),
                                None,
                            ),
                        ));
                    }
                    let source_path = download(&artifact.path)
                        .map_err(|error| artifact_projection_error(runner, job, run_id, error))?;
                    publications.push(ArtifactPublication {
                        id: artifact.id,
                        kind: artifact.kind,
                        source_path,
                        mime: artifact.mime,
                        metadata_json: artifact.metadata_json,
                        expected_size_bytes: artifact.size_bytes,
                        expected_sha256: artifact.sha256,
                        artifact_type: ArtifactPublicationType::File,
                    });
                }
                "directory" => {
                    let expected_tree_sha256 = artifact.sha256.as_deref().filter(|hash| !hash.is_empty()).ok_or_else(|| {
                        artifact_projection_error(runner, job, run_id, Error::validation_invalid_argument(
                            "artifact.sha256",
                            "declared terminal directory artifact is missing its tree SHA-256",
                            Some(artifact.id.clone()),
                            None,
                        ))
                    })?;
                    let source_path = download(&artifact.path)
                        .map_err(|error| artifact_projection_error(runner, job, run_id, error))?;
                    publications.push(ArtifactPublication {
                        id: artifact.id,
                        kind: artifact.kind,
                        source_path,
                        mime: None,
                        metadata_json: artifact.metadata_json,
                        expected_size_bytes: None,
                        expected_sha256: Some(expected_tree_sha256.to_string()),
                        artifact_type: ArtifactPublicationType::Directory,
                    });
                }
                _ => {
                    return Err(artifact_projection_error(
                        runner,
                        job,
                        run_id,
                        Error::validation_invalid_argument(
                            "artifact.type",
                            "declared terminal artifact must provide downloadable file or directory bytes, not a URL or live runner reference",
                            Some(artifact.id),
                            None,
                        ),
                    ));
                }
            }
        }
        store
            .publish_run_artifacts_with_owner(&run, &publications, |owner| {
                retain_controller_observation(owner, Some(job))
            })
            .map_err(|error| artifact_projection_error(runner, job, run_id, error))?;
        mirrored.push(
            store.get_run(&run.id)?.ok_or_else(|| {
                Error::internal_unexpected("published controller run is unreadable")
            })?,
        );
    }
    Ok(mirrored)
}

fn artifact_projection_error(runner: &Runner, job: &Job, run_id: &str, source: Error) -> Error {
    let retryable = !permanent_artifact_provenance_error(&source);
    Error::new(
        source.code,
        format!(
            "controller could not durably project all artifacts for Lab runner job '{}' run '{}'; terminal output is withheld",
            job.id, run_id
        ),
        json!({
            "runner_id": runner.id,
            "runner_job_id": job.id.to_string(),
            "run_id": run_id,
            "source_error": { "code": source.code.as_str(), "message": source.message, "details": source.details },
            "reconciliation_command": format!("homeboy runs show {run_id}"),
            "artifact_reconciliation_command": format!("homeboy runs artifacts {run_id}"),
        }),
    )
    .with_retryable(retryable)
    .with_hint(if retryable {
        format!("Reconnect runner '{}' and retry job '{}' to reconcile its complete artifact set.", runner.id, job.id)
    } else {
        format!("Repair the malformed artifact provenance reported for job '{}' before retrying.", job.id)
    })
}

/// Only invalid producer provenance is terminal. Transport/session errors may
/// use validation-shaped public errors (for example an absent live session),
/// so code alone cannot turn every invalid-argument into a permanent result.
fn permanent_artifact_provenance_error(error: &Error) -> bool {
    matches!(error.code, ErrorCode::ValidationInvalidArgument)
        && matches!(
            error.details.get("field").and_then(Value::as_str),
            Some("artifact.provenance")
                | Some("artifact.size_bytes")
                | Some("artifact.sha256")
                | Some("artifact.mime")
        )
}

fn missing_required_run_projection(
    runner: &Runner,
    job: &Job,
    run_id: &str,
    source: Option<Error>,
) -> Error {
    let permanently_missing = source
        .as_ref()
        .is_some_and(|error| missing_optional_run_projection(error, run_id));
    let mut details = json!({
        "runner_id": runner.id,
        "runner_job_id": job.id.to_string(),
        "run_id": run_id,
        "reconciliation_command": format!("homeboy runs show {run_id}"),
        "artifact_reconciliation_command": format!("homeboy runs artifacts {run_id}"),
    });
    if let Some(source) = source {
        details["source_error"] = json!({
            "code": source.code.as_str(),
            "message": source.message,
            "details": source.details,
        });
    }
    Error::new(
        ErrorCode::InternalUnexpected,
        format!(
            "Lab runner job '{}' completed, but controller durability projection for declared run '{}' is unavailable; terminal output is withheld until its run and artifacts are persisted",
            job.id, run_id
        ),
        details,
    )
    .with_retryable(!permanently_missing)
    .with_hint(if permanently_missing {
        format!(
            "The runner no longer has declared run '{run_id}'. Repair the producer provenance for job '{}' and rerun it before sharing artifact URLs.",
            job.id
        )
    } else {
        format!(
            "Reconnect runner '{}' and retry the command to reconcile job '{}' before sharing artifact URLs.",
            runner.id, job.id
        )
    })
}

fn missing_optional_run_projection(error: &Error, run_id: &str) -> bool {
    error.details.get("http_status").and_then(Value::as_u64) == Some(404)
        && error.details.get("path").and_then(Value::as_str)
            == Some(&format!("/runs/{}", encode_uri_component(run_id)))
}

/// Remote observations supply evidence; the accepted controller job remains
/// the authority for a colliding run's identity, custody and terminal state.
fn retain_controller_observation(owner: &RunRecord, job: Option<&Job>) -> Result<bool> {
    if !controller_owns_observation(owner) {
        return Ok(false);
    }
    let accepted_run_id = job
        .and_then(|job| job.runner_job_projection.as_ref())
        .and_then(|projection| projection.lifecycle.as_ref())
        .and_then(|lifecycle| lifecycle.durable_run_id.as_deref());
    if accepted_run_id != Some(owner.id.as_str()) {
        return Err(Error::validation_invalid_argument(
            "observation.owner",
            "remote observation lacks the accepted claim for its controller owner",
            Some(owner.id.clone()),
            None,
        ));
    }
    Ok(true)
}

fn controller_owns_observation(run: &RunRecord) -> bool {
    run.metadata_json.get("agent_task_run").is_some()
        || run.metadata_json.get("kind").and_then(Value::as_str) == Some("runner_exec")
}

fn import_run_if_absent(store: &ObservationStore, run: &RunRecord) -> Result<()> {
    store
        .publish_run_artifacts_with_owner(run, &[], |owner| {
            retain_controller_observation(owner, None)
        })
        .map(|_| ())
}

fn import_artifact_if_absent(store: &ObservationStore, artifact: &ArtifactRecord) -> Result<()> {
    if store.get_artifact(&artifact.id)?.is_some() {
        return Ok(());
    }
    store.import_artifact(artifact)
}

/// A completed remote observation has already published immutable artifact
/// identity and integrity metadata. Materialize those bytes in the controller
/// store before terminal daemon-job retention can remove the remote lookup.
fn import_mirrored_artifact(store: &ObservationStore, artifact: &ArtifactRecord) -> Result<()> {
    import_mirrored_artifact_with_downloader(store, artifact, |path| {
        // Internal: materializing mirrored bytes for the controller store, not
        // an operator pull (#10585).
        Ok(super::download::download_remote_artifact_with_intent(
            path,
            None,
            RunnerDownloadIntent::InternalFetch,
        )?
        .output_path)
    })
}

pub(super) fn import_mirrored_artifact_with_downloader<F>(
    store: &ObservationStore,
    artifact: &ArtifactRecord,
    download: F,
) -> Result<()>
where
    F: FnOnce(&str) -> Result<std::path::PathBuf>,
{
    // Only a fully identified remote artifact has a durable-byte contract.
    // References without integrity metadata remain on the live-fetch path.
    if artifact.artifact_type != "remote_file"
        || artifact.size_bytes.is_none()
        || artifact.sha256.as_deref().is_none_or(str::is_empty)
    {
        return import_artifact_if_absent(store, artifact);
    }
    if let Some(existing) = store.get_artifact(&artifact.id)? {
        if existing.run_id == artifact.run_id
            && existing.kind == artifact.kind
            && existing.size_bytes == artifact.size_bytes
            && existing.sha256 == artifact.sha256
            && existing.artifact_type == "file"
        {
            return Ok(());
        }
        return Err(Error::validation_invalid_argument(
            "artifact_id",
            format!(
                "mirrored artifact `{}` conflicts with existing controller ownership or integrity metadata",
                artifact.id
            ),
            Some(artifact.id.clone()),
            None,
        ));
    }
    let downloaded_path = download(&artifact.path)?;
    store.record_verified_artifact_with_id(
        &artifact.run_id,
        &artifact.kind,
        downloaded_path,
        &artifact.id,
        artifact.size_bytes,
        artifact.sha256.as_deref(),
        artifact.metadata_json.clone(),
    )?;
    Ok(())
}

pub(super) fn primary_mirrored_run(remote_runs: &[RunRecord]) -> Option<RunRecord> {
    remote_runs
        .iter()
        .find(|run| {
            run.metadata_json
                .get(homeboy_core::extension::workload::WORKLOAD_COMPARE_METADATA_KEY)
                .is_some()
        })
        .cloned()
}
