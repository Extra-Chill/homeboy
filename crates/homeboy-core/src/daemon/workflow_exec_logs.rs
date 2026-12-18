//! Publish snapshots of a failed exec's daemon-owned stream logs to its run.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::artifact_ref::artifact_uri;
use crate::observation::ObservationStore;
use crate::{Error, Result};

const STREAMS: [&str; 2] = ["stdout", "stderr"];
// Keep each snapshot readable by `runs artifact show`.
const MAX_LOG_BYTES: usize = 1024 * 1024;

pub(super) fn stream_paths(dir: &Path) -> [PathBuf; 2] {
    [dir.join("stdout.log"), stderr_path(dir)]
}

pub(super) fn stderr_path(dir: &Path) -> PathBuf {
    dir.join("stderr.log")
}

pub(super) fn failure_details(instance: &str, step: &str, job_id: &str) -> Result<String> {
    let dir = super::step_job::step_job_dir(job_id)?;
    let store = ObservationStore::open_initialized()?;
    let mut summaries = [String::new(), String::new()];
    let mut references = Vec::new();
    for (index, (stream, path)) in STREAMS.into_iter().zip(stream_paths(&dir)).enumerate() {
        let mut file = match File::open(path) {
            Ok(file) => file,
            // Jobs admitted before split capture, or that never spawned.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(log_io(error)),
        };
        let size = file.metadata().map_err(log_io)?.len();
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_LOG_BYTES as u64)
            .read_to_end(&mut bytes)
            .map_err(log_io)?;
        let mut text = crate::redaction::redact_string(&String::from_utf8_lossy(&bytes));
        summaries[index] = text.clone();
        let truncated = size > MAX_LOG_BYTES as u64 || text.len() > MAX_LOG_BYTES;
        if truncated {
            let marker = "\n[Remaining output truncated]\n";
            text.truncate(text.floor_char_boundary(MAX_LOG_BYTES - marker.len()));
            text.push_str(marker);
        }
        if size > MAX_LOG_BYTES as u64 {
            let mut tail = Vec::new();
            file.seek(SeekFrom::Start(size.saturating_sub(MAX_LOG_BYTES as u64)))
                .map_err(log_io)?;
            file.take(MAX_LOG_BYTES as u64)
                .read_to_end(&mut tail)
                .map_err(log_io)?;
            if let Some(last) = String::from_utf8_lossy(&tail)
                .lines()
                .rfind(|line| !line.trim().is_empty())
            {
                summaries[index].push('\n');
                summaries[index].push_str(&crate::redaction::redact_string(last));
            }
        }
        let id = format!("workflow-exec-{job_id}-{stream}");
        if store.get_artifact(&id)?.is_none() {
            let mut snapshot = tempfile::Builder::new()
                .suffix(".log")
                .tempfile()
                .map_err(log_io)?;
            snapshot.write_all(text.as_bytes()).map_err(log_io)?;
            store.record_artifact_with_id(instance, "workflow-exec-log", snapshot.path(), &id,
                json!({"step_id": step, "stream": stream, "truncated": truncated, "bytes_seen": size}))?;
        }
        references.push(format!("{stream}: {}", artifact_uri(instance, &id)));
    }
    let mut details = Vec::new();
    if let Some(summary) =
        homeboy_engine_primitives::text::failure_output_summary(&summaries[0], &summaries[1])
    {
        details.push(crate::redaction::redact_string(&summary));
    }
    details.extend(references);
    Ok(details.join("; "))
}

fn log_io(error: std::io::Error) -> Error {
    Error::internal_io(
        error.to_string(),
        Some("retain workflow exec output".into()),
    )
}
