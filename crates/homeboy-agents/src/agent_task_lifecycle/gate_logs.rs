//! Retain the captured gate streams as inspectable text artifacts.
use std::io::Write;

use homeboy_core::artifact_ref::artifact_uri;
use homeboy_core::{Error, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::AgentTaskLifecycleStore;

// Keep the retained log within the UTF-8 text reader's 1 MiB input budget.
const MAX_LOG_BYTES: usize = 1024 * 1024;
pub(crate) const TRUNCATED: &str = "[Earlier gate output truncated]\n";

pub(super) fn retain(
    lifecycle: &AgentTaskLifecycleStore,
    run_id: &str,
    promotion: &mut Value,
) -> Result<()> {
    let Some(gates) = promotion
        .get_mut("deterministic_gates")
        .and_then(Value::as_array_mut)
    else {
        return Ok(());
    };
    let mut store = None;
    for (index, gate) in gates.iter_mut().enumerate() {
        if !gate.is_object() || gate["visibility"] == "private" || gate["status"] == "skipped" {
            continue;
        }
        let stdout = gate["stdout"].as_str().unwrap_or_default();
        let stderr = gate["stderr"].as_str().unwrap_or_default();
        if stdout.is_empty()
            && stderr.is_empty()
            && (!gate["exit_code"].is_number() || gate["status"] == "unavailable")
        {
            continue;
        }
        if store.is_none() {
            store = Some(lifecycle.open_observation_initialized()?);
        }
        let gate_id = gate["id"].as_str().unwrap_or("verify");
        gate["log_artifact_ref"] = json!(retain_log(
            store.as_ref().expect("observation store opened"),
            run_id,
            "verify",
            index,
            gate_id,
            [stdout, stderr],
            ["stdout", "stderr"]
                .iter()
                .any(|stream| { gate["capture"][*stream]["truncated"].as_bool() == Some(true) }),
        )?);
    }
    Ok(())
}

pub(crate) fn retain_log(
    observations: &homeboy_core::observation::ObservationStore,
    run_id: &str,
    step: &str,
    index: usize,
    gate_id: &str,
    streams: [&str; 2],
    capture_truncated: bool,
) -> Result<String> {
    let [mut stdout, mut stderr] = streams.map(|stream| {
        homeboy_core::redaction::redact_string(&crate::agent_task_review_dossier::plain_text(
            stream,
        ))
    });
    let separator = if stdout.is_empty() || stderr.is_empty() {
        ""
    } else {
        "\n"
    };
    let oversize = stdout.len() + stderr.len() + separator.len() > MAX_LOG_BYTES;
    let truncated = capture_truncated || oversize;
    let prefix = if capture_truncated
        && !oversize
        && !stdout.contains(TRUNCATED)
        && !stderr.contains(TRUNCATED)
    {
        TRUNCATED
    } else {
        ""
    };
    let budget = MAX_LOG_BYTES - prefix.len() - separator.len();
    if stdout.len() + stderr.len() > budget {
        // Bound each stream separately so clipping the joined log cannot
        // take the end of stdout and the beginning of stderr with it.
        let stdout_budget = (budget / 2).max(budget.saturating_sub(stderr.len()));
        let stderr_budget = budget - stdout.len().min(stdout_budget);
        clip_middle(&mut stdout, stdout_budget);
        clip_middle(&mut stderr, stderr_budget);
    }
    let content = format!("{prefix}{stdout}{separator}{stderr}");
    let mut digest = Sha256::new();
    // Scope the immutable log to its owning run, gate and recorded bytes.
    if step != "verify" {
        digest.update(step.as_bytes());
    }
    digest.update(
        serde_json::to_vec(&(run_id, index, gate_id, &content))
            .map_err(|error| Error::internal_json(error.to_string(), None))?,
    );
    let id = format!("gate-log-{:x}", digest.finalize());
    if observations.get_artifact(&id)?.is_none() {
        // Stage beside the run's durable artifacts, not under the ambient
        // TMPDIR: a detached worker can outlive the temp root it inherited
        // (#20937), and a reclaimed temp root must not fail a complete Cook.
        let staging = observations.artifact_root()?.join(run_id);
        std::fs::create_dir_all(&staging).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create gate log staging {}", staging.display())),
            )
        })?;
        let mut file = tempfile::Builder::new()
            .prefix(".gate-log-")
            .suffix(".log")
            .tempfile_in(&staging)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some("create gate log".into()))
            })?;
        file.write_all(content.as_bytes()).map_err(|error| {
            Error::internal_io(error.to_string(), Some("write gate log".into()))
        })?;
        observations.record_artifact_with_id(
            run_id,
            "gate-log",
            file.path(),
            &id,
            json!({
                "gate_id": gate_id,
                "step": step,
                "truncated": truncated,
            }),
        )?;
    }
    Ok(artifact_uri(run_id, &id))
}

fn clip_middle(stream: &mut String, limit: usize) {
    if stream.len() > limit {
        let budget = limit - TRUNCATED.len() - 1;
        let head = stream.floor_char_boundary(budget / 2);
        let tail = stream.ceil_char_boundary(stream.len() - (budget - head));
        stream.replace_range(head..tail, &format!("\n{TRUNCATED}"));
    }
}
