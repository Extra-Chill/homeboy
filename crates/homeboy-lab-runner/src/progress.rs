use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{json, Value};

use homeboy_core::redaction::RedactionPolicy;

pub(crate) use homeboy_core::daemon::runner_exec_job::PROGRESS_LINE_PREFIX as RUNNER_PROGRESS_LINE_PREFIX;
pub(crate) const RUNNER_PROGRESS_SCHEMA: &str = "homeboy/runner-progress/v1";
pub(crate) const PROMOTION_PROGRESS_FRAME_SCHEMA: &str = "homeboy/promotion-progress-frame/v1";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildProgressEnvelope {
    schema: String,
    #[serde(default)]
    phase: Option<String>,
    #[serde(default)]
    current_item: Option<String>,
    #[serde(default)]
    completed: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    metadata: Option<Value>,
}

pub(crate) fn parse_child_progress_line(
    line: &str,
    env: &HashMap<String, String>,
    secret_env_names: &[String],
) -> Option<Value> {
    let value = decode_child_progress_line(line)?;
    Some(redact_progress_value(value, env, secret_env_names))
}

pub(crate) fn decode_child_progress_line(line: &str) -> Option<Value> {
    let payload = line.strip_prefix(RUNNER_PROGRESS_LINE_PREFIX)?;
    let envelope: ChildProgressEnvelope = serde_json::from_str(payload).ok()?;
    if envelope.schema != RUNNER_PROGRESS_SCHEMA
        || envelope
            .phase
            .as_ref()
            .is_some_and(|value| value.trim().is_empty() || value.len() > 2048)
        || envelope
            .current_item
            .as_ref()
            .is_some_and(|value| value.trim().is_empty() || value.len() > 8192)
        || envelope
            .completed
            .zip(envelope.total)
            .is_some_and(|(completed, total)| completed > total)
        || (envelope.phase.is_none()
            && envelope.current_item.is_none()
            && envelope.completed.is_none()
            && envelope.total.is_none()
            && envelope.metadata.is_none())
    {
        return None;
    }

    Some(json!({
        "schema": RUNNER_PROGRESS_SCHEMA,
        "phase": envelope.phase,
        "current_item": envelope.current_item,
        "completed": envelope.completed,
        "total": envelope.total,
        "metadata": envelope.metadata,
    }))
}

/// Protocol frames are control data, not command output. Only remove a line
/// after it passed the same strict parser used for durable progress events.
pub(crate) fn remove_child_progress_lines(stdout: &str) -> String {
    stdout
        .split_inclusive('\n')
        .filter(|line| decode_child_progress_line(line.trim_end_matches('\n')).is_none())
        .collect()
}

fn redact_progress_value(
    value: Value,
    env: &HashMap<String, String>,
    secret_env_names: &[String],
) -> Value {
    let policy = RedactionPolicy::default();
    let mut secrets = env
        .iter()
        .filter_map(|(name, value)| {
            (!value.is_empty()
                && (policy.is_sensitive_key(name)
                    || secret_env_names.iter().any(|secret| secret == name)))
            .then_some(value.as_str())
        })
        .collect::<Vec<_>>();
    secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
    redact_child_progress(value, &|text| {
        secrets.iter().fold(text.to_string(), |text, secret| {
            text.replace(secret, policy.replacement())
        })
    })
}

/// Mask decoded strings before applying the general policy, so JSON escaping
/// or policy replacements cannot hide a secret from the matcher.
pub(crate) fn redact_child_progress(mut value: Value, mask: &dyn Fn(&str) -> String) -> Value {
    fn mask_metadata(value: &mut Value, mask: &dyn Fn(&str) -> String, policy: &RedactionPolicy) {
        match value {
            Value::String(text) => *text = mask(text),
            Value::Array(items) => {
                for item in items {
                    mask_metadata(item, mask, policy);
                }
            }
            Value::Object(fields) => {
                *fields = std::mem::take(fields)
                    .into_iter()
                    .map(|(key, mut value)| {
                        if policy.is_sensitive_key(&key) || policy.is_sensitive_header(&key) {
                            value = Value::String(policy.replacement().to_string());
                        } else {
                            mask_metadata(&mut value, mask, policy);
                        }
                        (mask(&key), value)
                    })
                    .collect();
            }
            _ => {}
        }
    }

    let policy = RedactionPolicy::default();
    if let Some(fields) = value.as_object_mut() {
        for (key, value) in fields {
            if key != "schema" {
                mask_metadata(value, mask, &policy);
            }
        }
    }
    policy.redact_json(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_redacts_a_valid_child_progress_envelope() {
        let mut env = HashMap::new();
        env.insert("TOKEN".to_string(), "secret-value".to_string());
        let line = format!(
            "{RUNNER_PROGRESS_LINE_PREFIX}{{\"schema\":\"{RUNNER_PROGRESS_SCHEMA}\",\"phase\":\"import\",\"current_item\":\"secret-value\",\"completed\":1,\"total\":3,\"metadata\":{{\"token\":\"abc\"}}}}"
        );

        let event = parse_child_progress_line(&line, &env, &["TOKEN".to_string()])
            .expect("valid progress event");

        assert_eq!(event["phase"], "import");
        assert_eq!(event["current_item"], "[REDACTED]");
        assert_eq!(event["metadata"]["token"], "[REDACTED]");
    }

    #[test]
    fn rejects_malformed_and_terminal_state_forging_lines() {
        let env = HashMap::new();
        assert!(parse_child_progress_line("ordinary output", &env, &[]).is_none());
        assert!(parse_child_progress_line(
            &format!("{RUNNER_PROGRESS_LINE_PREFIX}{{not-json}}"),
            &env,
            &[]
        )
        .is_none());
        assert!(parse_child_progress_line(
            &format!("{RUNNER_PROGRESS_LINE_PREFIX}{{\"schema\":\"{RUNNER_PROGRESS_SCHEMA}\",\"phase\":\"done\",\"status\":\"succeeded\"}}"),
            &env,
            &[]
        )
        .is_none());
    }

    #[test]
    fn removes_only_valid_protocol_frames_from_terminal_stdout() {
        let frame = format!(
            "{RUNNER_PROGRESS_LINE_PREFIX}{{\"schema\":\"{RUNNER_PROGRESS_SCHEMA}\",\"phase\":\"promotion\",\"metadata\":{{\"promotion\":{{\"schema\":\"{PROMOTION_PROGRESS_FRAME_SCHEMA}\",\"message\":\"promotion progress\"}}}}}}\n"
        );
        let stdout = format!("{frame}result\n{RUNNER_PROGRESS_LINE_PREFIX}not-json\n");

        assert_eq!(
            remove_child_progress_lines(&stdout),
            format!("result\n{RUNNER_PROGRESS_LINE_PREFIX}not-json\n")
        );
    }
}
