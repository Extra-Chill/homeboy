use serde::Serialize;
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::agent_task::AgentTaskEvidenceRef;
use crate::agent_task_executor_evidence::{
    RUNTIME_STDERR_EVIDENCE_KIND, RUNTIME_STDOUT_EVIDENCE_KIND,
};
use crate::agent_task_provider::structured_error::{
    normalize_runtime_stream_error, normalized_structured_error, read_runtime_stream_tail,
    RUNTIME_STREAM_TAIL_BYTES,
};
use crate::agent_task_scheduler::{AgentTaskAggregate, AgentTaskPlan};
use homeboy_core::redaction::{self, RedactionPolicy};
use homeboy_core::Result;

const EVIDENCE_TEXT_LIMIT: usize = 16 * 1024;

#[derive(Serialize)]
pub struct AgentTaskHydratedEvidence {
    pub kind: String,
    pub label: Option<String>,
    pub task_id: Option<String>,
    pub uri: String,
    pub source: String,
    pub status: String,
    pub truncated: bool,
    pub bytes_read: Option<usize>,
    pub omitted_bytes: Option<u64>,
    pub content: Value,
    pub error: Option<String>,
}

pub fn hydrate_evidence_ref(
    run_id: &str,
    evidence_ref: &AgentTaskEvidenceRef,
    task_id: Option<&str>,
    plan: Option<&AgentTaskPlan>,
    aggregate: Option<&AgentTaskAggregate>,
) -> AgentTaskHydratedEvidence {
    let hydrated = if evidence_ref.uri.starts_with("homeboy://agent-task/") {
        hydrate_homeboy_evidence_ref(run_id, &evidence_ref.uri, task_id, plan, aggregate)
    } else if evidence_ref.uri.starts_with("file://") {
        hydrate_file_evidence_ref(&evidence_ref.uri)
    } else if let Some(path) = local_evidence_path(&evidence_ref.uri) {
        hydrate_local_path_evidence_ref(&path)
    } else {
        Ok(HydratedContent {
            source: "unsupported".to_string(),
            truncated: false,
            bytes_read: None,
            omitted_bytes: None,
            content: json!({
                "summary": "Evidence ref is recorded but this URI scheme is not hydratable by runs evidence yet.",
                "unsupported_ref": evidence_ref.uri,
                "supported_refs": ["homeboy://agent-task/run/<run-id>/<section>", "file://<absolute-path>", "local filesystem path"],
                "next_action": "Use a file:// URI or local path for evidence stored on this machine; otherwise inspect the producing provider or artifact store for this ref.",
            }),
        })
    };

    match hydrated {
        Ok(content) => AgentTaskHydratedEvidence {
            kind: evidence_ref.kind.clone(),
            label: evidence_ref.label.clone(),
            task_id: task_id.map(str::to_string),
            uri: evidence_ref.uri.clone(),
            source: content.source,
            status: "ok".to_string(),
            truncated: content.truncated,
            bytes_read: content.bytes_read,
            omitted_bytes: content.omitted_bytes,
            content: redaction::redact_json(&content.content),
            error: None,
        },
        Err(error) => AgentTaskHydratedEvidence {
            kind: evidence_ref.kind.clone(),
            label: evidence_ref.label.clone(),
            task_id: task_id.map(str::to_string),
            uri: evidence_ref.uri.clone(),
            source: "error".to_string(),
            status: "error".to_string(),
            truncated: false,
            bytes_read: None,
            omitted_bytes: None,
            content: Value::Null,
            error: Some(redaction::redact_string(&error.message)),
        },
    }
}

struct HydratedContent {
    source: String,
    truncated: bool,
    bytes_read: Option<usize>,
    omitted_bytes: Option<u64>,
    content: Value,
}

fn hydrate_homeboy_evidence_ref(
    run_id: &str,
    uri: &str,
    task_id: Option<&str>,
    plan: Option<&AgentTaskPlan>,
    aggregate: Option<&AgentTaskAggregate>,
) -> Result<HydratedContent> {
    if let Some(diagnostic) = hydrate_typed_diagnostic_ref(uri, task_id, aggregate) {
        return Ok(diagnostic);
    }
    let parsed = parse_agent_task_homeboy_uri(uri)?;
    if parsed.run_id != run_id {
        return Err(homeboy_core::Error::validation_invalid_argument(
            "evidence_ref",
            format!(
                "evidence ref points at run {} but command is hydrating run {run_id}",
                parsed.run_id
            ),
            Some(uri.to_string()),
            None,
        ));
    }

    let content = match parsed.section.as_str() {
        "plan" => match (plan, task_id.or(parsed.task.as_deref())) {
            (Some(plan), Some(task_id)) => plan
                .tasks
                .iter()
                .find(|task| task.task_id == task_id)
                .map(|task| json!(task))
                .unwrap_or_else(|| json!({ "missing_task": task_id })),
            (Some(plan), None) => json!(plan),
            (None, _) => json!({ "summary": "plan is not available for this run" }),
        },
        "aggregate" if parsed.evidence.is_some() => {
            let outcome = aggregate.and_then(|aggregate| {
                aggregate.outcomes.iter().find(|outcome| {
                    Some(outcome.task_id.as_str()) == parsed.outcome.as_deref()
                        && task_id.is_none_or(|task| task == outcome.task_id)
                })
            });
            let selected_uri = selected_runner_evidence_uri(uri);
            let selected =
                outcome
                    .zip(selected_uri.as_deref())
                    .and_then(|(outcome, selected_uri)| {
                        let reference = outcome
                            .evidence_refs
                            .iter()
                            .find(|reference| reference.uri == selected_uri)?;
                        let projection = outcome.metadata["runner_evidence_projection"]
                            .get(parsed.evidence.as_deref()?)?;
                        Some((reference, projection))
                    });
            let (reference, projection) = selected.ok_or_else(|| {
                homeboy_core::Error::validation_invalid_argument(
                    "evidence_ref",
                    "runner evidence selector was not retained in this aggregate",
                    None,
                    None,
                )
            })?;
            return Ok(HydratedContent {
                source: "homeboy".to_string(),
                truncated: projection["truncated"].as_bool().unwrap_or_default(),
                bytes_read: projection["bytes_read"].as_u64().and_then(|bytes| usize::try_from(bytes).ok()),
                omitted_bytes: projection["omitted_bytes"].as_u64(),
                content: match projection.get("content") {
                    Some(content) => homeboy_core::observation::store::metadata_payloads::resolve_runner_evidence_content(
                        content,
                        &homeboy_core::paths::artifact_root()?,
                    )?,
                    None => json!({
                        "evidence": reference,
                        "projection": projection,
                        "summary": "Only this evidence reference was retained; the original runner content is unavailable.",
                    }),
                },
            });
        }
        "aggregate" => match (aggregate, parsed.outcome.as_deref().or(task_id)) {
            (Some(aggregate), Some(task_id)) => {
                let mut aggregate =
                    crate::agent_task_artifacts::reviewer_facing_aggregate(aggregate);
                if let Some(outcome) = aggregate
                    .outcomes
                    .iter_mut()
                    .find(|outcome| outcome.task_id == task_id)
                {
                    homeboy_core::observation::store::metadata_payloads::resolve_runner_evidence(
                        &mut outcome.metadata,
                        &homeboy_core::paths::artifact_root()?,
                    )?;
                    json!(outcome)
                } else {
                    json!({ "missing_outcome": task_id })
                }
            }
            (Some(aggregate), None) => {
                let mut aggregate =
                    crate::agent_task_artifacts::reviewer_facing_aggregate(aggregate);
                crate::agent_task_artifacts::resolve_aggregate_runner_evidence(
                    &mut aggregate,
                    &homeboy_core::paths::artifact_root()?,
                )?;
                json!(aggregate)
            }
            (None, _) => json!({ "summary": "aggregate is not available for this run" }),
        },
        "artifacts" => {
            let aggregate = aggregate.ok_or_else(|| {
                homeboy_core::Error::validation_invalid_argument(
                    "evidence_ref",
                    "outcome artifacts are not available for this run",
                    Some(uri.to_string()),
                    None,
                )
            })?;
            let task = task_id.or(parsed.task.as_deref());
            let Some(artifact_id) = parsed.artifact.as_deref() else {
                let artifacts = aggregate
                    .outcomes
                    .iter()
                    .filter(|outcome| task.map(|task| outcome.task_id == task).unwrap_or(true))
                    .flat_map(|outcome| outcome.artifacts.iter())
                    .map(crate::agent_task_artifacts::reviewer_facing_artifact)
                    .collect::<Vec<_>>();
                return Ok(HydratedContent {
                    source: "homeboy".to_string(),
                    truncated: false,
                    bytes_read: None,
                    omitted_bytes: None,
                    content: json!({ "artifacts": artifacts }),
                });
            };
            let matches = aggregate
                .outcomes
                .iter()
                .filter(|outcome| task.map(|task| outcome.task_id == task).unwrap_or(true))
                .flat_map(|outcome| {
                    outcome
                        .artifacts
                        .iter()
                        .map(move |artifact| (outcome, artifact))
                })
                .filter(|(_, artifact)| artifact.id == artifact_id)
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                return Err(homeboy_core::Error::validation_invalid_argument(
                    "evidence_ref",
                    "artifact evidence ref did not resolve exactly one artifact",
                    Some(uri.to_string()),
                    None,
                ));
            }
            let (outcome, artifact) = matches[0];
            json!({
                "task_id": outcome.task_id,
                "status": outcome.status,
                "artifact": crate::agent_task_artifacts::reviewer_facing_artifact(artifact),
            })
        }
        "logs" => serde_json::to_value(super::logs(run_id)?)
            .unwrap_or_else(|_| json!({ "summary": "logs could not be serialized" })),
        "status" => serde_json::to_value(super::control_plane_run(run_id)?)
            .unwrap_or_else(|_| json!({ "summary": "status could not be serialized" })),
        "gates" => {
            let gate_id = parsed.gate.as_deref().ok_or_else(|| {
                homeboy_core::Error::validation_invalid_argument(
                    "evidence_ref",
                    "gate evidence refs require a gate fragment",
                    Some(uri.to_string()),
                    None,
                )
            })?;
            let record = crate::agent_task_lifecycle::status(run_id)?;
            let promotion =
                super::recorded_promotion_report(record.cook_delivery())?.ok_or_else(|| {
                    homeboy_core::Error::validation_invalid_argument(
                        "evidence_ref",
                        "gate evidence has no persisted promotion report",
                        Some(uri.to_string()),
                        None,
                    )
                })?;
            persisted_gate_evidence(promotion, gate_id, uri)?
        }
        section => json!({
            "summary": format!("homeboy runs evidence does not hydrate section '{section}' yet"),
        }),
    };

    let content = if parsed.section == "plan" {
        json!({ "format": "json", "value": content })
    } else {
        content
    };

    Ok(HydratedContent {
        source: "homeboy".to_string(),
        truncated: false,
        bytes_read: None,
        omitted_bytes: None,
        content,
    })
}

fn persisted_gate_evidence(promotion: Value, gate_id: &str, uri: &str) -> Result<Value> {
    let promotion: crate::agent_task_promotion::AgentTaskPromotionReport =
        serde_json::from_value(promotion).map_err(|error| {
            homeboy_core::Error::validation_invalid_argument(
                "evidence_ref",
                format!("persisted promotion report is invalid: {error}"),
                Some(uri.to_string()),
                None,
            )
        })?;
    let gate = promotion
        .deterministic_gates
        .into_iter()
        .find(|gate| gate.id == gate_id)
        .ok_or_else(|| {
            homeboy_core::Error::validation_invalid_argument(
                "evidence_ref",
                "gate evidence ref did not resolve a persisted gate",
                Some(uri.to_string()),
                None,
            )
        })?;
    Ok(json!(gate))
}

/// Provider failures emit typed `homeboy://agent-task/<diagnostic-class>` refs.
/// Their durable content is the matching aggregate diagnostic, not a local file.
fn hydrate_typed_diagnostic_ref(
    uri: &str,
    task_id: Option<&str>,
    aggregate: Option<&AgentTaskAggregate>,
) -> Option<HydratedContent> {
    let diagnostic_class = uri.strip_prefix("homeboy://agent-task/")?;
    if diagnostic_class.starts_with("run/") || diagnostic_class.contains('/') {
        return None;
    }
    let diagnostic = aggregate?.outcomes.iter().find_map(|outcome| {
        task_id
            .map(|task_id| task_id == outcome.task_id)
            .unwrap_or(true)
            .then(|| {
                outcome
                    .diagnostics
                    .iter()
                    .find(|diagnostic| diagnostic.class == diagnostic_class)
                    .map(|diagnostic| (outcome, diagnostic))
            })
            .flatten()
    });
    let content = match diagnostic {
        Some((outcome, diagnostic)) => json!({
            "task_id": outcome.task_id,
            "status": outcome.status,
            "failure_classification": outcome.failure_classification,
            "diagnostic": diagnostic,
        }),
        None => json!({
            "summary": "The typed diagnostic is not present in this durable aggregate.",
            "diagnostic_class": diagnostic_class,
        }),
    };
    Some(HydratedContent {
        source: "homeboy".to_string(),
        truncated: false,
        bytes_read: None,
        omitted_bytes: None,
        content,
    })
}

fn hydrate_file_evidence_ref(uri: &str) -> Result<HydratedContent> {
    let path = file_uri_path(uri)?;
    hydrate_local_path_evidence_ref(&path)
}

fn hydrate_local_path_evidence_ref(path: &Path) -> Result<HydratedContent> {
    let metadata =
        fs::metadata(path).map_err(|error| file_evidence_io_error("metadata", path, error))?;
    if metadata.is_dir() {
        let mut entries = fs::read_dir(path)
            .map_err(|error| file_evidence_io_error("read_dir", path, error))?
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .take(257)
            .collect::<Vec<_>>();
        entries.sort();
        let truncated = entries.len() > 256;
        entries.truncate(256);
        return Ok(HydratedContent {
            source: "directory".to_string(),
            truncated,
            bytes_read: None,
            omitted_bytes: None,
            content: json!({ "path": path, "entries": entries }),
        });
    }
    if !metadata.is_file() {
        return Err(homeboy_core::Error::validation_invalid_argument(
            "evidence_ref",
            "file evidence ref does not point at a regular file",
            None,
            None,
        ));
    }

    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| {
            file.take((EVIDENCE_TEXT_LIMIT + 1) as u64)
                .read_to_end(&mut bytes)
        })
        .map_err(|error| file_evidence_io_error("read", path, error))?;
    let truncated = bytes.len() > EVIDENCE_TEXT_LIMIT;
    let visible = &bytes[..bytes.len().min(EVIDENCE_TEXT_LIMIT)];
    let text = String::from_utf8_lossy(visible);
    let redacted_text = redaction::redact_string(&text);
    let content = serde_json::from_str::<Value>(&redacted_text)
        .map(|value| json!({ "format": "json", "value": value }))
        .unwrap_or_else(|_| json!({ "format": "text", "text": redacted_text }));

    Ok(HydratedContent {
        source: "file".to_string(),
        truncated,
        bytes_read: Some(visible.len()),
        omitted_bytes: truncated
            .then_some(metadata.len().saturating_sub(EVIDENCE_TEXT_LIMIT as u64)),
        content,
    })
}

fn file_evidence_io_error(
    operation: &str,
    path: &Path,
    error: std::io::Error,
) -> homeboy_core::Error {
    homeboy_core::Error::internal_io(
        error.to_string(),
        Some(format!(
            "agent_task.evidence.hydrate.{operation}: {}",
            path.display()
        )),
    )
}

fn local_evidence_path(uri: &str) -> Option<PathBuf> {
    if uri.contains("://") || uri.contains('\0') || uri.trim().is_empty() {
        return None;
    }
    let path = Path::new(uri);
    if path.is_absolute() || path.exists() {
        Some(path.to_path_buf())
    } else {
        None
    }
}

fn file_uri_path(uri: &str) -> Result<PathBuf> {
    let raw = uri.strip_prefix("file://").ok_or_else(|| {
        homeboy_core::Error::validation_invalid_argument(
            "evidence_ref",
            "file evidence ref must start with file://",
            Some(uri.to_string()),
            None,
        )
    })?;
    if raw.is_empty() || raw.contains('\0') {
        return Err(homeboy_core::Error::validation_invalid_argument(
            "evidence_ref",
            "file evidence ref path is empty or invalid",
            Some(uri.to_string()),
            None,
        ));
    }
    Ok(Path::new(raw).to_path_buf())
}

struct ParsedAgentTaskUri {
    run_id: String,
    section: String,
    task: Option<String>,
    outcome: Option<String>,
    evidence: Option<String>,
    artifact: Option<String>,
    gate: Option<String>,
}

fn parse_agent_task_homeboy_uri(uri: &str) -> Result<ParsedAgentTaskUri> {
    let rest = uri
        .strip_prefix("homeboy://agent-task/run/")
        .ok_or_else(|| {
            homeboy_core::Error::validation_invalid_argument(
                "evidence_ref",
                "unsupported homeboy runs evidence ref",
                Some(uri.to_string()),
                None,
            )
        })?;
    let (path, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let mut parts = path.split('/');
    let run_id = parts.next().unwrap_or_default();
    let section = parts.next().unwrap_or_default();
    if run_id.is_empty() || section.is_empty() || parts.next().is_some() {
        return Err(homeboy_core::Error::validation_invalid_argument(
            "evidence_ref",
            "homeboy runs evidence ref must contain exactly a run id and section",
            Some(uri.to_string()),
            None,
        ));
    }

    let run_id =
        homeboy_core::execution_contract::decode_uri_component_strict(run_id).ok_or_else(|| {
            homeboy_core::Error::validation_invalid_argument(
                "evidence_ref",
                "homeboy runs evidence ref has malformed run id encoding",
                Some(uri.to_string()),
                None,
            )
        })?;
    Ok(ParsedAgentTaskUri {
        run_id,
        section: section.to_string(),
        task: fragment_value(fragment, "task", uri)?,
        outcome: fragment_value(fragment, "outcome", uri)?,
        evidence: fragment_value(fragment, "evidence", uri)?,
        artifact: fragment_value(fragment, "artifact", uri)?,
        gate: fragment_value(fragment, "gate", uri)?,
    })
}

fn fragment_value(fragment: &str, key: &str, uri: &str) -> Result<Option<String>> {
    for part in fragment.split('&') {
        let Some((candidate, value)) = part.split_once('=') else {
            continue;
        };
        if candidate == key && !value.is_empty() {
            return homeboy_core::execution_contract::decode_uri_component_strict(value)
                .map(Some)
                .ok_or_else(|| {
                    homeboy_core::Error::validation_invalid_argument(
                        "evidence_ref",
                        "homeboy runs evidence ref has malformed fragment encoding",
                        Some(uri.to_string()),
                        None,
                    )
                });
        }
    }
    Ok(None)
}

pub fn evidence_ref_task_id(evidence_ref: &AgentTaskEvidenceRef) -> Option<String> {
    parse_agent_task_homeboy_uri(&evidence_ref.uri)
        .ok()
        .and_then(|parsed| parsed.task.or(parsed.outcome))
}

pub(crate) fn runner_evidence_digest(kind: &str, uri: &str) -> String {
    homeboy_engine_primitives::content_hash::sha256_hex(format!("{kind}\0{uri}").as_bytes())
}

pub(crate) fn snapshot_runner_evidence(uri: &str) -> Option<Value> {
    let evidence = hydrate_file_evidence_ref(uri).ok()?;
    Some(redaction::redact_json(&json!({
        "content": evidence.content,
        "truncated": evidence.truncated,
        "bytes_read": evidence.bytes_read,
        "omitted_bytes": evidence.omitted_bytes,
    })))
}

/// Keep the complete owned selector for a projected runner evidence entry.
pub(crate) fn selected_runner_evidence_uri(uri: &str) -> Option<String> {
    use homeboy_core::execution_contract::encode_uri_component;
    let parsed = parse_agent_task_homeboy_uri(uri).ok()?;
    let task = parsed.outcome?;
    let digest = parsed.evidence?;
    if parsed.section != "aggregate"
        || digest.len() != 64
        || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        || [&parsed.run_id, &task]
            .into_iter()
            .any(|id| id.contains('\0') || redaction::redact_string(id) != *id)
    {
        return None;
    }
    let canonical = format!(
        "homeboy://agent-task/run/{}/aggregate#outcome={}&evidence={digest}",
        encode_uri_component(&parsed.run_id),
        encode_uri_component(&task)
    );
    (uri == canonical).then_some(canonical)
}

/// Retain only the selectors owned by the artifact-evidence grammar. Unknown
/// fragments may carry credentials and must never survive status projection.
pub(crate) fn selected_artifact_reference_uri(uri: &str) -> Option<String> {
    let parsed = homeboy_core::artifact_ref::AgentTaskArtifactSelector::parse(uri)?;
    for identifier in [&parsed.run_id, &parsed.task_id, &parsed.logical_artifact_id] {
        if identifier.is_empty()
            || identifier.contains('\0')
            || homeboy_core::redaction::redact_string(identifier) != *identifier
        {
            return None;
        }
    }
    Some(parsed.uri())
}

pub fn hydrate_evidence_summary(task_id: &str, evidence: &AgentTaskEvidenceRef) -> Option<Value> {
    if let Some(summary) = runtime_stream_evidence_summary(task_id, evidence) {
        return Some(summary);
    }
    let path = evidence.uri.strip_prefix("file://")?;
    if !path.ends_with(".json") {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let redacted = RedactionPolicy::default().redact_json(&value);
    Some(json!({
        "task_id": task_id,
        "kind": evidence.kind,
        "label": evidence.label,
        "uri": evidence.uri,
        "summary": evidence_json_summary(&redacted, Path::new(path).parent()),
    }))
}

const EVIDENCE_DIAGNOSTIC_MAX_BYTES: usize = 64 * 1024;
const EVIDENCE_DIAGNOSTIC_MAX_COUNT: usize = 64;
const EVIDENCE_DIAGNOSTIC_MAX_DEPTH: usize = 16;

/// Read bounded, redacted diagnostics and process streams for root-cause
/// ranking. The compact evidence summary deliberately previews only three
/// diagnostics, so callers must use this reader before presentation bounds.
pub fn hydrate_evidence_diagnostics(evidence: &AgentTaskEvidenceRef) -> Option<Value> {
    if let Some(value) = runtime_stream_evidence_diagnostics(evidence) {
        return Some(value);
    }
    let path = evidence.uri.strip_prefix("file://")?;
    if !path.ends_with(".json") {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut raw = Vec::with_capacity(EVIDENCE_DIAGNOSTIC_MAX_BYTES + 1);
    file.take((EVIDENCE_DIAGNOSTIC_MAX_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > EVIDENCE_DIAGNOSTIC_MAX_BYTES {
        return Some(json!({
            "diagnostics": [],
            "process_streams": [],
            "truncation": {
                "truncated": true,
                "reason": "evidence_bytes",
                "limit_bytes": EVIDENCE_DIAGNOSTIC_MAX_BYTES,
            },
        }));
    }
    let raw = String::from_utf8(raw).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let redacted = RedactionPolicy::default().redact_json(&value);
    let mut diagnostics = Vec::new();
    let mut budget = DiagnosticBudget::default();
    collect_diagnostics(&redacted, &mut diagnostics, 0, &mut budget);
    let mut streams = process_stream_summaries(&redacted, Path::new(path).parent());
    // The runtime evidence index embeds the adapter-normalized structured
    // error persisted at execution time. Surface it through the same stream
    // channel so the diagnostic chain still sees the provider's terminal
    // error even when the raw runtime log is no longer hydratable.
    if let Some(error) = find_normalized_structured_error(&redacted, 0) {
        let already_surfaced = streams.as_array().is_some_and(|streams| {
            streams
                .iter()
                .any(|stream| stream.get("structured_error").is_some())
        });
        if !already_surfaced {
            streams = match streams {
                Value::Array(mut streams) => {
                    streams.push(json!({
                        "name": "stdout",
                        "source": "runtime_evidence_index",
                        "status": "available",
                        "structured_error": error,
                    }));
                    Value::Array(streams)
                }
                other => other,
            };
        }
    }
    Some(json!({
        "diagnostics": diagnostics,
        "process_streams": streams,
        "usage": {
            "diagnostic_count": budget.count,
            "diagnostic_bytes": budget.bytes,
        },
        "truncation": budget.projection(),
    }))
}

fn find_normalized_structured_error(value: &Value, depth: usize) -> Option<Value> {
    if depth > EVIDENCE_DIAGNOSTIC_MAX_DEPTH {
        return None;
    }
    if let Some(error) = value
        .get("structured_error")
        .and_then(normalized_structured_error)
    {
        return Some(error);
    }
    match value {
        Value::Object(values) => values
            .values()
            .find_map(|value| find_normalized_structured_error(value, depth + 1)),
        Value::Array(values) => values
            .iter()
            .find_map(|value| find_normalized_structured_error(value, depth + 1)),
        _ => None,
    }
}

/// Which provider runtime stream an evidence ref points at, if any. Matches
/// Homeboy's own runtime-stream evidence kinds first, then the runtime stream
/// file naming convention (`...runtime-stdout...` / `...runtime-stderr...`)
/// used by provider wrappers and the executor's own capture files.
fn runtime_stream_ref_stream_name(evidence: &AgentTaskEvidenceRef) -> Option<&'static str> {
    match evidence.kind.as_str() {
        kind if kind == RUNTIME_STDOUT_EVIDENCE_KIND => return Some("stdout"),
        kind if kind == RUNTIME_STDERR_EVIDENCE_KIND => return Some("stderr"),
        _ => {}
    }
    let name = Path::new(&evidence.uri)
        .file_name()?
        .to_string_lossy()
        .to_ascii_lowercase();
    if name.contains("runtime") && name.contains("stdout") {
        Some("stdout")
    } else if name.contains("runtime") && name.contains("stderr") {
        Some("stderr")
    } else {
        None
    }
}

fn runtime_stream_ref_path(evidence: &AgentTaskEvidenceRef) -> Option<PathBuf> {
    let raw = evidence
        .uri
        .strip_prefix("file://")
        .unwrap_or(&evidence.uri);
    if raw.contains("://") || raw.contains('\0') || raw.trim().is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    path.is_absolute().then_some(path)
}

/// Hydrate a provider runtime stream evidence ref (`provider-runtime-stdout`
/// and friends) into a bounded, redacted summary whose `message` is the
/// normalized structured error when the stream carries one (#13703).
fn runtime_stream_evidence_summary(
    task_id: &str,
    evidence: &AgentTaskEvidenceRef,
) -> Option<Value> {
    let stream_name = runtime_stream_ref_stream_name(evidence)?;
    let path = runtime_stream_ref_path(evidence)?;
    let stream = runtime_stream_file_summary(stream_name, "evidence_ref", &evidence.uri, &path);
    let structured = stream.get("structured_error");
    let stream_excerpt = |name: &str| {
        (stream.get("name").and_then(Value::as_str) == Some(name))
            .then(|| stream.get("excerpt").cloned().unwrap_or(Value::Null))
            .unwrap_or(Value::Null)
    };
    Some(json!({
        "task_id": task_id,
        "kind": evidence.kind,
        "label": evidence.label,
        "uri": evidence.uri,
        "summary": {
            "status": stream.get("status"),
            "failure_classification": structured
                .and_then(|error| error.get("failure_classification").cloned())
                .unwrap_or(Value::Null),
            "message": structured
                .and_then(|error| error.get("message").cloned())
                .unwrap_or(Value::Null),
            "command": Value::Null,
            "exit_code": Value::Null,
            "stderr_excerpt": stream_excerpt("stderr"),
            "stdout_excerpt": stream_excerpt("stdout"),
            "diagnostics": [],
            "process_streams": [stream],
        }
    }))
}

/// Contribute a provider runtime stream evidence ref to the diagnostic chain.
/// The stream summary (bounded tail, structured error) flows through the same
/// `process_streams` channel the diagnostic ranker already consumes.
fn runtime_stream_evidence_diagnostics(evidence: &AgentTaskEvidenceRef) -> Option<Value> {
    let stream_name = runtime_stream_ref_stream_name(evidence)?;
    let path = runtime_stream_ref_path(evidence)?;
    let stream = runtime_stream_file_summary(stream_name, "evidence_ref", &evidence.uri, &path);
    Some(json!({
        "diagnostics": [],
        "process_streams": [stream],
        "usage": {
            "diagnostic_count": 0,
            "diagnostic_bytes": 0,
        },
        "truncation": {
            "truncated": stream.get("truncated").and_then(Value::as_bool) == Some(true),
            "reason": "runtime_stream_tail",
            "limit_bytes": RUNTIME_STREAM_TAIL_BYTES,
        },
    }))
}

/// Summarize one runtime stream file: a bounded tail excerpt plus the
/// adapter-normalized structured error when the stream carries a terminal
/// provider error event. Vendor shapes are parsed by the provider adapter;
/// only its normalized output is attached here.
fn runtime_stream_file_summary(name: &str, source: &str, reference: &str, path: &Path) -> Value {
    let unavailable = |error: &str| {
        json!({
            "name": name,
            "source": source,
            "reference": reference,
            "status": "unavailable",
            "error": error,
        })
    };
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return unavailable("not_found");
    };
    if !metadata.file_type().is_file() {
        return unavailable("not_regular_file");
    }
    let Some(tail) = read_runtime_stream_tail(path) else {
        return unavailable("unreadable");
    };
    let mut summary = json!({
        "name": name,
        "source": source,
        "reference": reference,
        "status": "available",
        "excerpt": tail_excerpt(&tail.redacted),
        "truncated": tail.truncated,
    });
    if let Some(error) = normalize_runtime_stream_error(None, &tail.raw) {
        summary["structured_error"] = error;
    }
    summary
}

/// Excerpt the END of an already-redacted runtime stream tail. Runtime logs
/// append, so the terminal cause is the last thing written.
fn tail_excerpt(text: &str) -> String {
    const LIMIT: usize = 600;
    let trimmed = text.trim();
    if trimmed.chars().count() <= LIMIT {
        trimmed.to_string()
    } else {
        let suffix: String = trimmed
            .chars()
            .skip(trimmed.chars().count() - LIMIT)
            .collect();
        format!("...{suffix}")
    }
}

/// Find a provider runtime stream file next to the evidence file. Provider
/// runtimes write their stdout/stderr logs into the same artifact directory
/// as the agent result, without linking the two; discovering the sibling by
/// Homeboy's runtime-stream naming convention closes that gap without
/// teaching the generic layer any provider (#13703).
fn sibling_runtime_stream_summary(name: &str, stream_root: Option<&Path>) -> Option<Value> {
    let root = stream_root?;
    let mut candidates: Vec<PathBuf> = fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
                && runtime_stream_file_name_matches(path, name)
        })
        .collect();
    candidates.sort();
    // The lexicographically last match carries the highest attempt suffix.
    let path = candidates.pop()?;
    let reference = format!("file://{}", path.display());
    Some(runtime_stream_file_summary(
        name, "sibling", &reference, &path,
    ))
}

fn runtime_stream_file_name_matches(path: &Path, stream_name: &str) -> bool {
    let Some(file_name) = path.file_name() else {
        return false;
    };
    let file_name = file_name.to_string_lossy().to_ascii_lowercase();
    file_name.contains("runtime") && file_name.contains(stream_name)
}

fn evidence_json_summary(value: &Value, stream_root: Option<&Path>) -> Value {
    let streams = process_stream_summaries(value, stream_root);
    json!({
        "status": find_string_field(value, &["status", "state"]),
        "failure_classification": find_string_field(value, &["failure_classification", "failure_class", "classification", "class", "code", "kind"])
            .or_else(|| structured_stream_field(&streams, "failure_classification")),
        "message": find_string_field(value, &["message", "summary", "error", "detail", "reason"])
            .or_else(|| structured_stream_field(&streams, "message")),
        "command": find_string_field(value, &["command", "cmd", "failing_command"]),
        "exit_code": find_number_field(value, &["exit_code", "exit_status", "status_code"]),
        "stderr_excerpt": find_string_field(value, &["stderr", "stderr_excerpt"])
            .map(|text| excerpt(&text))
            .or_else(|| stream_excerpt(&streams, "stderr")),
        "stdout_excerpt": find_string_field(value, &["stdout", "stdout_excerpt"])
            .map(|text| excerpt(&text))
            .or_else(|| stream_excerpt(&streams, "stdout")),
        "diagnostics": first_diagnostics(value),
        "process_streams": streams,
    })
}

/// A field of the normalized structured error carried by one of the hydrated
/// streams, when the evidence JSON itself did not carry the fact.
fn structured_stream_field(streams: &Value, field: &str) -> Option<String> {
    streams
        .as_array()?
        .iter()
        .filter_map(|stream| stream.get("structured_error"))
        .find_map(|error| {
            error
                .get(field)
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
        })
}

/// The bounded, redacted excerpt of an available hydrated stream, when the
/// evidence JSON itself did not carry the stream inline.
fn stream_excerpt(streams: &Value, name: &str) -> Option<String> {
    streams
        .as_array()?
        .iter()
        .find(|stream| {
            stream.get("name").and_then(Value::as_str) == Some(name)
                && stream.get("status").and_then(Value::as_str) == Some("available")
        })
        .and_then(|stream| stream.get("excerpt").and_then(Value::as_str))
        .map(str::to_string)
}

/// Project executor process output without requiring a provider-specific wrapper
/// schema. The compact preview keeps malformed wrapper evidence actionable while
/// preserving a stable, bounded default diagnose payload.
fn process_stream_summaries(value: &Value, stream_root: Option<&Path>) -> Value {
    const LIMIT: usize = 600;
    let mut streams = Vec::new();
    collect_process_stream_summaries(value, &mut streams, LIMIT, stream_root, 0);
    // A provider runtime writes its stdout/stderr logs next to its result
    // artifacts without linking them. When the evidence JSON carries no
    // pointer to its own streams, hydrate the sibling runtime stream so the
    // actual provider failure reaches stdout_excerpt/stderr_excerpt and the
    // diagnostic chain instead of a null placeholder (#13703).
    for name in ["stdout", "stderr"] {
        if streams.len() >= 2 {
            break;
        }
        let already_present = streams
            .iter()
            .any(|stream| stream.get("name").and_then(Value::as_str) == Some(name));
        if already_present {
            continue;
        }
        if let Some(summary) = sibling_runtime_stream_summary(name, stream_root) {
            streams.push(summary);
        }
    }
    Value::Array(streams)
}

fn collect_process_stream_summaries(
    value: &Value,
    streams: &mut Vec<Value>,
    limit: usize,
    stream_root: Option<&Path>,
    depth: usize,
) {
    if streams.len() >= 2 || depth > EVIDENCE_DIAGNOSTIC_MAX_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            for name in ["stdout", "stderr"] {
                if streams.len() >= 2 {
                    return;
                }
                if let Some(text) = map.get(name).and_then(Value::as_str) {
                    streams.push(json!({
                        "name": name,
                        "source": "inline",
                        "status": "available",
                        "excerpt": excerpt_with_limit(text, limit),
                    }));
                } else if let Some(uri) = map.get(&format!("{name}_uri")).and_then(Value::as_str) {
                    streams.push(process_stream_file_summary(
                        name,
                        "uri",
                        uri,
                        limit,
                        stream_root,
                    ));
                } else if let Some(path) = map.get(&format!("{name}_path")).and_then(Value::as_str)
                {
                    streams.push(process_stream_file_summary(
                        name,
                        "path",
                        path,
                        limit,
                        stream_root,
                    ));
                }
            }
            for nested in map.values() {
                collect_process_stream_summaries(nested, streams, limit, stream_root, depth + 1);
            }
        }
        Value::Array(items) => {
            for nested in items {
                collect_process_stream_summaries(nested, streams, limit, stream_root, depth + 1);
            }
        }
        _ => {}
    }
}

fn process_stream_file_summary(
    name: &str,
    source: &str,
    reference: &str,
    limit: usize,
    stream_root: Option<&Path>,
) -> Value {
    let unavailable = |error: &str| {
        json!({
            "name": name,
            "source": source,
            "reference": reference,
            "status": "unavailable",
            "error": error,
        })
    };
    let path = if source == "uri" {
        let Some(path) = reference.strip_prefix("file://") else {
            return unavailable("unsupported_uri");
        };
        PathBuf::from(path)
    } else {
        if reference.contains("://") {
            return unavailable("unsupported_uri");
        }
        PathBuf::from(reference)
    };
    if reference.contains('\0') || !path.is_absolute() {
        return unavailable("invalid_path");
    }
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => metadata,
        Ok(_) => return unavailable("not_regular_file"),
        Err(error) => return unavailable(&error.kind().to_string()),
    };
    if metadata.file_type().is_symlink() {
        return unavailable("not_regular_file");
    }
    let Some(stream_root) = stream_root else {
        return unavailable("untrusted_path");
    };
    let root = match stream_root.canonicalize() {
        Ok(root) => root,
        Err(_) => return unavailable("untrusted_path"),
    };
    let path = match path.canonicalize() {
        Ok(path) if path.starts_with(&root) => path,
        Ok(_) => return unavailable("untrusted_path"),
        Err(error) => return unavailable(&error.kind().to_string()),
    };
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) => return unavailable(&error.kind().to_string()),
    };
    let mut bytes = Vec::with_capacity(limit + 1);
    if let Err(error) = file.take((limit + 1) as u64).read_to_end(&mut bytes) {
        return unavailable(&error.kind().to_string());
    }
    let truncated = bytes.len() > limit;
    bytes.truncate(limit);
    let excerpt = RedactionPolicy::default().redact_string(&String::from_utf8_lossy(&bytes));
    let mut summary = json!({
        "name": name,
        "source": source,
        "reference": reference,
        "status": "available",
        "excerpt": excerpt,
        "truncated": truncated,
    });
    // Terminal provider errors are appended at the end of a stream, past the
    // head excerpt. Scan the bounded tail through the provider adapter so a
    // structured error is promoted instead of collapsed to an exit code.
    if let Some(tail) = read_runtime_stream_tail(&path) {
        if let Some(error) = normalize_runtime_stream_error(None, &tail.raw) {
            summary["structured_error"] = error;
        }
    }
    summary
}

fn find_string_field(value: &Value, names: &[&str]) -> Option<String> {
    match value {
        Value::Object(map) => {
            for name in names {
                if let Some(text) = map.get(*name).and_then(Value::as_str) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
            map.values()
                .find_map(|nested| find_string_field(nested, names))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|nested| find_string_field(nested, names)),
        _ => None,
    }
}

fn find_number_field(value: &Value, names: &[&str]) -> Option<i64> {
    match value {
        Value::Object(map) => {
            for name in names {
                if let Some(number) = map.get(*name).and_then(Value::as_i64) {
                    return Some(number);
                }
            }
            map.values()
                .find_map(|nested| find_number_field(nested, names))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|nested| find_number_field(nested, names)),
        _ => None,
    }
}

fn first_diagnostics(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("diagnostics") {
                return Value::Array(items.iter().take(3).cloned().collect());
            }
            map.values()
                .find_map(|nested| match first_diagnostics(nested) {
                    Value::Array(items) if !items.is_empty() => Some(Value::Array(items)),
                    _ => None,
                })
                .unwrap_or_else(|| Value::Array(Vec::new()))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|nested| match first_diagnostics(nested) {
                Value::Array(items) if !items.is_empty() => Some(Value::Array(items)),
                _ => None,
            })
            .unwrap_or_else(|| Value::Array(Vec::new())),
        _ => Value::Array(Vec::new()),
    }
}

#[derive(Default)]
struct DiagnosticBudget {
    bytes: usize,
    count: usize,
    count_truncated: bool,
    bytes_truncated: bool,
    depth_truncated: bool,
}

impl DiagnosticBudget {
    fn projection(&self) -> Value {
        json!({
            "truncated": self.count_truncated || self.bytes_truncated || self.depth_truncated,
            "count_limit": EVIDENCE_DIAGNOSTIC_MAX_COUNT,
            "byte_limit": EVIDENCE_DIAGNOSTIC_MAX_BYTES,
            "depth_limit": EVIDENCE_DIAGNOSTIC_MAX_DEPTH,
            "count_truncated": self.count_truncated,
            "bytes_truncated": self.bytes_truncated,
            "depth_truncated": self.depth_truncated,
        })
    }
}

fn collect_diagnostics(
    value: &Value,
    diagnostics: &mut Vec<Value>,
    depth: usize,
    budget: &mut DiagnosticBudget,
) {
    if depth > EVIDENCE_DIAGNOSTIC_MAX_DEPTH {
        budget.depth_truncated = true;
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("diagnostics") {
                for item in items {
                    if diagnostics.len() >= EVIDENCE_DIAGNOSTIC_MAX_COUNT {
                        budget.count_truncated = true;
                        return;
                    }
                    let bytes = serde_json::to_vec(item).map_or(0, |bytes| bytes.len());
                    if budget.bytes.saturating_add(bytes) > EVIDENCE_DIAGNOSTIC_MAX_BYTES {
                        budget.bytes_truncated = true;
                        return;
                    }
                    budget.bytes += bytes;
                    budget.count += 1;
                    diagnostics.push(item.clone());
                }
            }
            for nested in map.values() {
                collect_diagnostics(nested, diagnostics, depth + 1, budget);
            }
        }
        Value::Array(items) => {
            for nested in items {
                collect_diagnostics(nested, diagnostics, depth + 1, budget);
            }
        }
        _ => {}
    }
}

fn excerpt(text: &str) -> String {
    excerpt_with_limit(text, 600)
}

fn excerpt_with_limit(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= limit {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(limit).collect();
        format!("{prefix}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_error::ErrorCode;

    #[test]
    fn diagnostic_collection_reports_count_and_depth_truncation() {
        let diagnostics = (0..=EVIDENCE_DIAGNOSTIC_MAX_COUNT)
            .map(|index| json!({ "class": "provider", "message": format!("failure-{index}") }))
            .collect::<Vec<_>>();
        let mut budget = DiagnosticBudget::default();
        let mut collected = Vec::new();
        collect_diagnostics(
            &json!({ "diagnostics": diagnostics }),
            &mut collected,
            0,
            &mut budget,
        );

        assert_eq!(collected.len(), EVIDENCE_DIAGNOSTIC_MAX_COUNT);
        assert_eq!(budget.projection()["count_truncated"], true);

        let mut nested = json!({ "diagnostics": [] });
        for _ in 0..=EVIDENCE_DIAGNOSTIC_MAX_DEPTH {
            nested = json!({ "nested": nested });
        }
        let mut depth_budget = DiagnosticBudget::default();
        collect_diagnostics(&nested, &mut Vec::new(), 0, &mut depth_budget);
        assert_eq!(depth_budget.projection()["depth_truncated"], true);

        let mut byte_budget = DiagnosticBudget::default();
        collect_diagnostics(
            &json!({ "diagnostics": [{
                "class": "provider",
                "message": "x".repeat(EVIDENCE_DIAGNOSTIC_MAX_BYTES)
            }] }),
            &mut Vec::new(),
            0,
            &mut byte_budget,
        );
        assert_eq!(byte_budget.projection()["bytes_truncated"], true);
    }

    #[test]
    fn agent_task_evidence_url_requires_supported_run_section_shape() {
        let parsed = parse_agent_task_homeboy_uri(
            "homeboy://agent-task/run/run-1/artifacts#task=task-1&artifact=patch-1",
        )
        .expect("portable artifact ref");
        assert_eq!(parsed.artifact.as_deref(), Some("patch-1"));
        assert!(parse_agent_task_homeboy_uri(
            "homeboy://agent-task/run/run-1/artifacts#artifact=%ZZ"
        )
        .is_err());
        assert!(
            parse_agent_task_homeboy_uri("homeboy://agent-task/run/run-1/artifacts/patch").is_err()
        );
        assert!(parse_agent_task_homeboy_uri("homeboy://agent-task/run/run-1").is_err());
        assert!(parse_agent_task_homeboy_uri("homeboy://agent-task/artifacts/run-1").is_err());
    }

    #[test]
    fn missing_file_evidence_retains_metadata_operation_path_and_os_error() {
        let path = tempfile::tempdir()
            .expect("temporary directory")
            .path()
            .join("missing-evidence.json");
        let expected_os_error = fs::metadata(&path).expect_err("missing file").to_string();

        let error = match hydrate_local_path_evidence_ref(&path) {
            Ok(_) => panic!("missing file evidence hydrated"),
            Err(error) => error,
        };

        assert_eq!(error.code, ErrorCode::InternalIoError);
        assert_eq!(error.message, "IO error");
        assert_eq!(error.details["error"], expected_os_error);
        assert_eq!(
            error.details["context"],
            format!("agent_task.evidence.hydrate.metadata: {}", path.display())
        );
    }

    #[test]
    fn directory_evidence_lists_artifact_root_entries() {
        let directory = tempfile::tempdir().expect("artifact directory");
        fs::write(directory.path().join("runtime.log"), "runtime").expect("write runtime log");
        fs::create_dir(directory.path().join("nested")).expect("create nested directory");

        let hydrated =
            hydrate_local_path_evidence_ref(directory.path()).expect("hydrate directory");

        assert_eq!(hydrated.source, "directory");
        assert_eq!(
            hydrated.content["entries"],
            json!(["nested", "runtime.log"])
        );
    }

    #[test]
    fn process_stream_summaries_hydrate_file_uris_with_redaction_and_a_byte_limit() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let stream = directory.path().join("provider.stderr");
        fs::write(&stream, format!("token=raw-secret\n{}", "x".repeat(700))).expect("write stream");

        let streams = process_stream_summaries(
            &json!({ "stderr_uri": format!("file://{}", stream.display()) }),
            Some(directory.path()),
        );
        let stream = &streams.as_array().expect("stream array")[0];

        assert_eq!(stream["source"], "uri");
        assert_eq!(stream["status"], "available");
        assert_eq!(stream["truncated"], true);
        assert!(stream["excerpt"]
            .as_str()
            .expect("stream excerpt")
            .contains("token=[REDACTED]"));
        assert!(!stream["excerpt"]
            .as_str()
            .expect("stream excerpt")
            .contains("raw-secret"));
    }

    #[test]
    fn process_stream_summaries_reject_unsafe_unreadable_or_untrusted_references() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let streams = process_stream_summaries(
            &json!({
                "stdout_uri": "https://example.test/provider.stdout",
                "stderr_path": directory.path(),
            }),
            Some(directory.path()),
        );
        let streams = streams.as_array().expect("stream array");

        assert_eq!(streams[0]["error"], "unsupported_uri");
        assert_eq!(streams[1]["error"], "not_regular_file");

        // A readable file outside the evidence directory is never followed.
        let stream_directory = tempfile::tempdir().expect("stream directory");
        let outside = stream_directory.path().join("provider.stderr");
        fs::write(&outside, "private stream").expect("write stream");
        let streams =
            process_stream_summaries(&json!({ "stderr_path": outside }), Some(directory.path()));
        assert_eq!(streams[0]["status"], "unavailable");
        assert_eq!(streams[0]["error"], "untrusted_path");
        assert!(streams[0].get("excerpt").is_none());
    }

    #[test]
    fn nested_runtime_index_error_is_hydrated_into_diagnose_streams() {
        let directory = tempfile::tempdir().expect("evidence directory");
        let evidence = directory.path().join("executor-result.json");
        fs::write(
            &evidence,
            serde_json::to_vec(&json!({
                "provider_response": {
                    "structured_error": {
                        "schema": "homeboy/provider-structured-error/v1",
                        "message": "account quota exhausted",
                        "status_code": 403,
                        "retryable": false,
                        "failure_classification": "provider_quota_exhausted"
                    }
                }
            }))
            .expect("evidence JSON"),
        )
        .expect("write evidence");

        let hydrated = hydrate_evidence_diagnostics(&AgentTaskEvidenceRef {
            kind: "provider-result".to_string(),
            uri: format!("file://{}", evidence.display()),
            label: None,
        })
        .expect("diagnostic evidence");

        assert_eq!(
            hydrated["process_streams"][0]["structured_error"]["message"],
            "account quota exhausted"
        );
    }

    #[test]
    fn typed_provider_diagnostic_ref_hydrates_from_the_durable_aggregate() {
        let aggregate: AgentTaskAggregate = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-aggregate/v1",
            "plan_id": "provider-preflight",
            "status": "failed",
            "totals": { "skipped": 0, "failed": 1 },
            "outcomes": [{
                "schema": "homeboy/agent-task-outcome/v1",
                "task_id": "cook",
                "status": "provider_error",
                "failure_classification": "provider",
                "diagnostics": [{
                    "class": "agent_task.provider_executable_missing",
                    "message": "pi is unavailable",
                    "data": { "provider": "pi" }
                }]
            }]
        }))
        .expect("aggregate");
        let evidence = AgentTaskEvidenceRef {
            kind: "diagnostic".to_string(),
            uri: "homeboy://agent-task/agent_task.provider_executable_missing".to_string(),
            label: None,
        };

        let hydrated = hydrate_evidence_ref(
            "controller-run",
            &evidence,
            Some("cook"),
            None,
            Some(&aggregate),
        );

        assert_eq!(hydrated.status, "ok");
        assert_eq!(hydrated.source, "homeboy");
        assert_eq!(
            hydrated.content["diagnostic"]["message"],
            "pi is unavailable"
        );
    }

    #[test]
    fn selected_artifact_reference_preserves_encoded_identity_without_unknown_fragments() {
        let uri = "homeboy://agent-task/run/run%2Fone/artifacts#task=task%20%26%20one&artifact=patch%2F%25%3F&access_token=private-value";
        let selected = selected_artifact_reference_uri(uri).expect("owned artifact reference");
        assert!(!selected.contains("private-value"));
        let parsed = parse_agent_task_homeboy_uri(&selected).expect("round trip");
        assert_eq!(parsed.run_id, "run/one");
        assert_eq!(parsed.task.as_deref(), Some("task & one"));
        assert_eq!(parsed.artifact.as_deref(), Some("patch/%?"));
    }

    #[test]
    fn selected_artifact_reference_rejects_ambiguous_or_unowned_selectors() {
        for uri in [
            "homeboy://agent-task/run/run/artifacts#task=one&artifact=patch&artifact=other",
            "homeboy://agent-task/run/run/artifacts#task=one&task=other&artifact=patch",
            "homeboy://agent-task/run/run/artifacts#task=one&artifact=%ZZ",
            "homeboy://agent-task/run/run/artifacts#task=one&artifact=token%3Dsecret",
            "homeboy://agent-task/run/run/artifacts#artifact=patch",
            "homeboy://agent-task/run/run/aggregate#task=one&artifact=patch",
            "https://example.test/artifacts#task=one&artifact=patch",
        ] {
            assert_eq!(selected_artifact_reference_uri(uri), None, "{uri}");
        }
    }

    #[test]
    fn gate_evidence_ref_resolves_the_persisted_full_output() {
        let evidence = persisted_gate_evidence(
            json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "gate_failed",
                "source": {"kind": "aggregate", "task_id": "cook"},
                "to_worktree": "fixture",
                "target": {"worktree": "fixture"},
                "candidate": {"base_sha": "base", "candidate_sha": "patch", "tree_sha": "tree"},
                "deterministic_gates": [{
                    "schema": "homeboy/agent-task-gate-report/v1",
                    "id": "gate-1",
                    "status": "failed",
                    "command": ["sh", "-lc", "opaque-gate"],
                    "exit_code": 101,
                    "stdout": "complete stdout, not a tail",
                    "stderr": "complete stderr, not a tail"
                }],
                "operator_notification": {"status": "blocked", "message": "red"}
            }),
            "gate-1",
            "homeboy://agent-task/run/run-1/gates#gate=gate-1",
        )
        .expect("persisted gate evidence resolves");

        assert_eq!(evidence["stdout"], "complete stdout, not a tail");
        assert_eq!(evidence["stderr"], "complete stderr, not a tail");
    }

    #[test]
    fn typed_diagnostic_without_a_matching_entry_remains_readable() {
        let evidence = AgentTaskEvidenceRef {
            kind: "diagnostic".to_string(),
            uri: "homeboy://agent-task/agent_task.provider_executable_missing".to_string(),
            label: None,
        };
        let aggregate: AgentTaskAggregate = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-aggregate/v1",
            "plan_id": "provider-preflight",
            "status": "failed",
            "totals": { "skipped": 0 },
            "outcomes": []
        }))
        .expect("aggregate");

        let hydrated =
            hydrate_evidence_ref("controller-run", &evidence, None, None, Some(&aggregate));

        assert_eq!(hydrated.status, "ok");
        assert_eq!(
            hydrated.content["diagnostic_class"],
            "agent_task.provider_executable_missing"
        );
    }
}
