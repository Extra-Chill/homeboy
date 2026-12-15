//! Retain the captured gate streams as inspectable text artifacts.
use std::io::Write;

use homeboy_core::artifact_ref::artifact_uri;
use homeboy_core::{Error, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::AgentTaskLifecycleStore;

// Keep the retained log within the UTF-8 text reader's 1 MiB input budget.
const MAX_LOG_BYTES: usize = 1024 * 1024;
const TRUNCATED: &str = "[Earlier gate output truncated]\n";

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
        let content = ["stdout", "stderr"]
            .into_iter()
            .filter_map(|stream| gate[stream].as_str().filter(|value| !value.is_empty()))
            .collect::<Vec<_>>()
            .join("\n");
        if content.is_empty() && (!gate["exit_code"].is_number() || gate["status"] == "unavailable")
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
            &content,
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
    content: &str,
    capture_truncated: bool,
) -> Result<String> {
    let content = homeboy_core::redaction::redact_string(
        &crate::agent_task_review_dossier::plain_text(content),
    );
    let truncated = capture_truncated || content.len() > MAX_LOG_BYTES;
    let content = if truncated {
        let budget = MAX_LOG_BYTES - TRUNCATED.len();
        let offset = content.ceil_char_boundary(content.len().saturating_sub(budget));
        format!("{TRUNCATED}{}", &content[offset..])
    } else {
        content
    };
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
        let mut file = tempfile::Builder::new()
            .suffix(".log")
            .tempfile()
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
