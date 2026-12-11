//! Compact inventory of artifacts recorded for a run or Cook.
use std::collections::BTreeSet;
use std::fmt::Write;

use homeboy::agents::agent_task_lifecycle::cook_index_from_observations;
use homeboy::core::artifact_ref::artifact_uri;
use homeboy::core::error::posix_quote_arg;
use homeboy::core::observation::{runs_service, ArtifactRecord, ObservationStore};
use serde::{Deserialize, Serialize};

use super::CmdResult;

#[derive(Debug, Clone, clap::Args)]
pub struct ArtifactListArgs {
    /// Run ID or Cook ID.
    pub(super) run_id: String,
}

#[derive(Debug, Serialize, serde::Deserialize)]
pub struct ArtifactListOutput {
    command: String,
    run_or_cook_id: String,
    artifacts: Vec<ArtifactListRow>,
}

#[derive(Debug, Serialize, serde::Deserialize)]
struct ArtifactListRow {
    run_id: String,
    id: String,
    handle: String,
    kind: String,
    step: Option<String>,
    gate: Option<String>,
    size_bytes: Option<i64>,
    show_command: String,
}

pub(crate) fn show_command(run_id: &str, artifact_id: &str) -> String {
    let separator = if run_id.starts_with('-') || artifact_id.starts_with('-') {
        "-- "
    } else {
        ""
    };
    format!(
        "homeboy runs artifact show {separator}{} {}",
        posix_quote_arg(run_id),
        posix_quote_arg(artifact_id)
    )
}

impl From<ArtifactRecord> for ArtifactListRow {
    fn from(artifact: ArtifactRecord) -> Self {
        let metadata = |paths: &[&str]| {
            paths.iter().find_map(|path| {
                artifact
                    .metadata_json
                    .pointer(path)?
                    .as_str()
                    .map(str::to_owned)
            })
        };
        Self {
            handle: artifact_uri(&artifact.run_id, &artifact.id),
            show_command: show_command(&artifact.run_id, &artifact.id),
            step: metadata(&["/step_id", "/step", "/agent_task/task_id", "/task_id"]),
            gate: metadata(&["/gate_id", "/gate"]),
            run_id: artifact.run_id,
            id: artifact.id,
            kind: artifact.kind,
            size_bytes: artifact.size_bytes,
        }
    }
}

pub(super) fn list(
    store: &ObservationStore,
    args: ArtifactListArgs,
) -> CmdResult<ArtifactListOutput> {
    let run_ids = if let Some(index) = cook_index_from_observations(store, &args.run_id)? {
        let mut seen = BTreeSet::new();
        index
            .attempts
            .into_iter()
            .map(|attempt| attempt.run_id)
            .chain([index.latest_run_id, index.cook_id])
            .filter(|id| seen.insert(id.clone()))
            .collect::<Vec<_>>()
    } else {
        vec![runs_service::require_run(store, &args.run_id)?.id]
    };
    let mut artifacts = Vec::new();
    for run_id in run_ids {
        artifacts.extend(
            store
                .list_artifacts(&run_id)?
                .into_iter()
                .map(ArtifactListRow::from),
        );
    }
    Ok((
        ArtifactListOutput {
            command: "runs.artifact.list".into(),
            run_or_cook_id: args.run_id,
            artifacts,
        },
        0,
    ))
}

pub(crate) fn render_table(value: &serde_json::Value) -> Option<String> {
    if value["variant"] != "artifact_list" {
        return None;
    }
    let output = ArtifactListOutput::deserialize(&value["payload"]).ok()?;
    if output.artifacts.is_empty() {
        return Some(format!(
            "No artifacts recorded for {}.\n",
            output.run_or_cook_id
        ));
    }
    let mut text = "RUN\tARTIFACT ID\tKIND\tSTEP\tGATE\tBYTES\tOPEN\n".to_owned();
    for artifact in output.artifacts {
        let size = artifact.size_bytes.map(|size| size.to_string());
        let _ = writeln!(
            text,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            artifact.run_id,
            artifact.id,
            artifact.kind,
            artifact.step.as_deref().unwrap_or("-"),
            artifact.gate.as_deref().unwrap_or("-"),
            size.as_deref().unwrap_or("-"),
            artifact.show_command
        );
    }
    Some(text)
}
