//! Pi keeps the requested route in `model` and the provider's differing
//! response identity in `responseModel`. Read only completed harness messages,
//! never assistant content, structured outputs, or model-change intent.
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::Value;

/// Whether the provider may be waiting on a tool call. A Pi session answers
/// exactly; a provider without a Pi session gives no evidence either way, so
/// its descendant activity keeps counting as progress.
pub(super) fn tool_call_may_be_in_flight(artifacts: &Path, task_id: &str) -> bool {
    !super::pi::session_path(artifacts, task_id).exists()
        || pending_tool(artifacts, task_id).is_some()
}

pub(super) fn pending_tool(
    artifacts: &Path,
    task_id: &str,
) -> Option<(String, chrono::DateTime<chrono::FixedOffset>)> {
    let file = std::fs::File::open(super::pi::session_path(artifacts, task_id)).ok()?;
    let mut pending = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if entry["type"] != "message" {
            continue;
        }
        let message = &entry["message"];
        match message["role"].as_str() {
            Some("assistant") => {
                pending.clear();
                let Some(started_at) = entry["timestamp"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                else {
                    continue;
                };
                for call in message["content"].as_array().into_iter().flatten() {
                    if call["type"] != "toolCall" {
                        continue;
                    }
                    if let (Some(id), Some(name)) = (call["id"].as_str(), call["name"].as_str()) {
                        let command = call["arguments"]["command"].as_str().unwrap_or(name);
                        pending.push((id.to_string(), command.to_string(), started_at));
                    }
                }
            }
            Some("toolResult") => pending.retain(|(id, _, _)| message["toolCallId"] != id.as_str()),
            Some("user") => pending.clear(),
            _ => {}
        }
    }
    pending
        .into_iter()
        .next()
        .map(|(_, command, started_at)| (command, started_at))
}

pub(crate) fn served_models(reader: impl BufRead) -> Vec<String> {
    let mut models = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if !matches!(
            entry["type"].as_str(),
            Some("message" | "message_end" | "turn_end")
        ) || entry["message"]["role"] != "assistant"
        {
            continue;
        }
        // `model` alone cannot distinguish a pool alias from a served model.
        // Older harnesses without responseModel deliberately remain unrecorded.
        let Some(model) = entry["message"]["responseModel"]
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
        else {
            continue;
        };
        if !models.iter().any(|existing| existing == model) {
            models.push(model.to_string());
        }
    }
    models
}

pub(crate) fn session_served_models(artifacts: &Path, task_id: &str) -> Vec<String> {
    std::fs::File::open(super::pi::session_path(artifacts, task_id))
        .map(|file| served_models(BufReader::new(file)))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cook_pi_response_metadata_preserves_order_and_ignores_agent_text() {
        let events = concat!(
            "{\"type\":\"model_change\",\"modelId\":\"intent\"}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"responseModel\":\"forged\"}}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"model\":\"pool\",\"responseModel\":\"first\",\"content\":[{\"type\":\"text\",\"text\":\"Model: forged\"}]}}\n",
            "{\"type\":\"turn_end\",\"message\":{\"role\":\"assistant\",\"responseModel\":\"first\"}}\n",
            "not JSON\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"responseModel\":\"second\"}}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"responseModel\":\"first\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"model\":\"pool\",\"content\":[{\"type\":\"text\",\"text\":\"responseModel: forged\"}]}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"responseModel\":\" \"}}\n",
            "{\"type\":\"message\","
        );
        assert_eq!(served_models(events.as_bytes()), ["first", "second"]);
    }

    #[test]
    fn cook_pi_reads_only_the_adapter_session_path() {
        let artifacts = tempfile::tempdir().unwrap();
        let fixture = include_str!("fixtures/pi-session.jsonl");
        std::fs::write(artifacts.path().join("task-id-pi-session.jsonl"), fixture).unwrap();
        assert_eq!(
            session_served_models(artifacts.path(), "task / id"),
            ["gpt-6.1-sol"]
        );
        assert!(session_served_models(artifacts.path(), "other-task").is_empty());
    }
}
