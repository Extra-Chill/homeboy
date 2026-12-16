//! Rolling activity from Pi RPC stdout and the supervisor's worktree sample.

use crate::agent_task_lifecycle::ProviderActivitySnapshot;
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use std::time::Instant;

#[derive(Default)]
pub(super) struct LiveActivity {
    offset: usize,
    scanned: usize,
    calls: u64,
    turns: u64,
    in_flight: u64,
    last_tool: Option<String>,
    files: Option<usize>,
    phase: Phase,
    phase_started_ms: u64,
    totals_ms: [u64; 3],
    last_activity: Option<&'static str>,
    last_activity_at: Option<chrono::DateTime<chrono::Utc>>,
    last_published: Option<Instant>,
    dirty: bool,
}

#[derive(Clone, Copy, Default)]
enum Phase {
    #[default]
    Startup,
    Model,
    Tool,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Model => "model",
            Self::Tool => "tool",
        }
    }
}

impl LiveActivity {
    pub(super) fn observe(&mut self, output: &[u8], elapsed_ms: u64) {
        let start = self.scanned;
        self.scanned = output.len();
        let Some(end) = output[start..].iter().rposition(|&byte| byte == b'\n') else {
            return;
        };
        let end = start + end;
        let complete = &output[self.offset..end];
        self.offset = end + 1;
        for line in complete.split(|&byte| byte == b'\n') {
            let Ok(event) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let activity = match event["type"].as_str() {
                Some("tool_execution_start") => {
                    self.calls += 1;
                    self.in_flight += 1;
                    self.last_tool = event["toolName"].as_str().map(|name| {
                        // Only show file arguments. Command text and tool content can
                        // contain credentials and must not enter the live record.
                        let path = match name {
                            "edit" | "read" | "write" => event["args"]["path"].as_str(),
                            _ => None,
                        };
                        let shorten = |value: &str| {
                            homeboy_core::redaction::redact_string(value)
                                .chars()
                                .filter(|ch| !ch.is_control())
                                .take(120)
                                .collect::<String>()
                        };
                        path.map_or_else(
                            || shorten(name),
                            |path| format!("{} {}", shorten(name), shorten(path)),
                        )
                    });
                    "tool started"
                }
                Some("tool_execution_end") => {
                    self.in_flight = self.in_flight.saturating_sub(1);
                    "tool finished"
                }
                Some("turn_start") => "turn started",
                Some("turn_end") => {
                    self.turns += 1;
                    "turn finished"
                }
                _ => continue,
            };
            let phase = if self.in_flight > 0 {
                Phase::Tool
            } else {
                Phase::Model
            };
            let previous = self.phase as usize;
            if previous != phase as usize {
                self.totals_ms[previous] += elapsed_ms.saturating_sub(self.phase_started_ms);
                self.phase_started_ms = elapsed_ms;
                self.phase = phase;
            }
            self.mark_activity(activity);
        }
    }

    pub(super) fn observe_workspace(&mut self, files: Option<usize>, advanced: bool) {
        if let Some(files) = files {
            if self.files != Some(files) {
                self.files = Some(files);
                self.dirty = true;
            }
        }
        if advanced {
            self.mark_activity("worktree changed");
        }
    }

    fn mark_activity(&mut self, activity: &'static str) {
        self.last_activity = Some(activity);
        self.last_activity_at = Some(chrono::Utc::now());
        self.dirty = true;
    }

    pub(super) fn snapshot(
        &mut self,
        elapsed_ms: u64,
        flush: bool,
    ) -> Option<ProviderActivitySnapshot> {
        if let Some(previous) = self.last_published {
            if !flush && (!self.dirty || previous.elapsed().as_secs() < 1) {
                return None;
            }
        }
        self.last_published = Some(Instant::now());
        self.dirty = false;
        let mut totals = self.totals_ms;
        totals[self.phase as usize] += elapsed_ms.saturating_sub(self.phase_started_ms);
        Some(ProviderActivitySnapshot {
            sub_phase: self.phase.name().into(),
            sampled_at: chrono::Utc::now(),
            elapsed_ms,
            last_activity: self.last_activity.unwrap_or("provider started").into(),
            last_activity_at: self.last_activity_at,
            last_tool_call: self.last_tool.clone(),
            tool_call_count: self.calls,
            turn_count: self.turns,
            files_changed: self.files,
            phase_elapsed_ms: ["startup", "model", "tool"]
                .into_iter()
                .map(str::to_owned)
                .zip(totals)
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_provider_activity_accumulates_rpc_events_and_worktree_samples() {
        let mut activity = LiveActivity::default();
        let mut output = br#"{"type":"turn_start"}
{"type":"tool_execution_start","toolName":"edit","args":{"path":"src/foo.php"}}
{"type":"tool_execution_end"}"#
            .to_vec();
        activity.observe(&output, 100);
        let running = json!(activity.snapshot(150, false).unwrap());
        assert_eq!(running["sub_phase"], "tool");
        assert_eq!(running["phase_elapsed_ms"]["tool"], 50);
        output.extend_from_slice(b"\n{\"type\":\"turn_end\"}\n");
        activity.observe(&output, 200);
        activity.observe(&output, 300);
        activity.observe_workspace(Some(2), true);
        let next = json!(activity.snapshot(350, true).unwrap());
        assert_eq!(next["last_tool_call"], "edit src/foo.php");
        assert_eq!(next["tool_call_count"], 1);
        assert_eq!(next["turn_count"], 1);
        assert_eq!(next["files_changed"], 2);
        assert_eq!(
            next["phase_elapsed_ms"],
            json!({"startup":100,"tool":100,"model":150})
        );
    }
}
