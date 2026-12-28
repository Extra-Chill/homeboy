//! Gate phase spans (#17893).
//!
//! A gate command may print `homeboy-gate-phase name=<id> seconds=<n>` lines
//! on stdout or stderr. Each well-formed line becomes one phase entry on
//! the gate report, in the order read. Malformed lines are ordinary output.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Line prefix a gate prints to report one of its phases.
pub const GATE_PHASE_MARKER: &str = "homeboy-gate-phase";
/// Whole line a failing gate prints, on stdout or stderr, to declare that this
/// run's failure is its final verdict on the candidate (#21228).
pub const GATE_FINAL_VERDICT_MARKER: &str = "homeboy-gate-verdict final";
/// Most phases one gate report records.
pub const MAX_GATE_PHASES: usize = 64;
const MAX_PHASE_NAME_LEN: usize = 64;
/// Ordinary marker lines stay small; only the exact artifact prefix opts in
/// to the separate bounded payload budget.
const MAX_MARKER_LINE_BYTES: usize = 256;
const ARTIFACT_MARKER_PREFIX: &str = "homeboy-gate-test-artifact ";
const MAX_ARTIFACT_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Artifacts under this reference prefix are the gate's own outcome, which
/// its caller reads on success as well as failure (Cook self-review's
/// `review ai` outcome). Other artifacts are failure diagnosis only.
pub const GATE_OUTCOME_ARTIFACT_PREFIX: &str = "homeboy://gate-outcome/";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GateTestArtifact {
    pub reference: String,
    pub contents: String,
}

impl GateTestArtifact {
    pub(crate) fn is_outcome(&self) -> bool {
        self.reference.starts_with(GATE_OUTCOME_ARTIFACT_PREFIX)
    }

    pub(crate) fn diagnoses_infrastructure(&self) -> bool {
        !self.is_outcome()
            && serde_json::from_str::<serde_json::Value>(&self.contents)
                .is_ok_and(|diagnosis| diagnosis["category"] == "infrastructure")
    }

    /// Extension-neutral diagnosis contract: JSON artifacts may supply short
    /// top-level cause/message/detail/reason/summary/remediation strings.
    /// Never scrape log text.
    pub(crate) fn diagnosis_summary(&self) -> Vec<String> {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&self.contents) else {
            return Vec::new();
        };
        [
            "cause",
            "message",
            "detail",
            "reason",
            "summary",
            "remediation",
        ]
        .into_iter()
        .filter_map(|field| {
            let text = value.get(field)?.as_str()?;
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                return None;
            }
            Some(format!(
                "{field}: {}",
                text.chars().take(1024).collect::<String>()
            ))
        })
        .collect()
    }
}

/// One phase a gate reported about itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskGatePhase {
    pub name: String,
    pub elapsed_ms: u64,
    /// Time the runner read the marker. Absent on older reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<DateTime<Utc>>,
}

/// Parse one line. `None` unless the whole line is a well-formed marker.
pub fn parse_gate_phase_line(line: &str) -> Option<AgentTaskGatePhase> {
    let mut tokens = line.split_whitespace();
    if tokens.next()? != GATE_PHASE_MARKER {
        return None;
    }
    let name = tokens.next()?.strip_prefix("name=")?;
    let seconds = tokens.next()?.strip_prefix("seconds=")?;
    if tokens.next().is_some() || !valid_phase_name(name) {
        return None;
    }
    Some(AgentTaskGatePhase {
        name: name.to_string(),
        elapsed_ms: seconds_to_ms(seconds)?,
        read_at: None,
    })
}

fn valid_phase_name(name: &str) -> bool {
    (1..=MAX_PHASE_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// `<digits>[.<digits>]` only: no sign, exponent, `inf` or `nan`.
fn seconds_to_ms(seconds: &str) -> Option<u64> {
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, "0"));
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(whole) || !digits(fraction) {
        return None;
    }
    let value: f64 = seconds.parse().ok()?;
    Some((value * 1000.0).round().min(u64::MAX as f64) as u64)
}

/// Remove [`GATE_FINAL_VERDICT_MARKER`] lines from `output` and report whether
/// there were any. The declaration is kept as a report field, so the output
/// still ends in the gate's own failure text and structured results still parse.
pub(super) fn take_final_verdict(output: &mut String) -> bool {
    let is_marker = |line: &str| line.trim() == GATE_FINAL_VERDICT_MARKER;
    if !output.lines().any(is_marker) {
        return false;
    }
    *output = output
        .split_inclusive('\n')
        .filter(|line| !is_marker(line))
        .collect();
    true
}

#[derive(Debug, Default)]
struct MarkerStream {
    pending: Vec<u8>,
    discarding: bool,
    read_at: Option<DateTime<Utc>>,
}

/// Parse markers before output is dropped from the bounded capture. Partial
/// lines belong to their own pipe, but the report limits apply to both pipes.
#[derive(Debug, Default)]
pub(crate) struct GatePhaseCollector {
    stdout: MarkerStream,
    stderr: MarkerStream,
    phases: Vec<AgentTaskGatePhase>,
    pub(crate) artifacts: Vec<GateTestArtifact>,
}

impl GatePhaseCollector {
    pub(crate) fn push(&mut self, bytes: &[u8], is_stderr: bool) {
        let stream = if is_stderr {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        let mut artifacts = (!is_stderr).then_some(&mut self.artifacts);
        let read_at = Utc::now();
        stream.read_at = Some(read_at);
        for &byte in bytes {
            if byte == b'\n' {
                if !stream.discarding {
                    Self::take_line(
                        &stream.pending,
                        read_at,
                        &mut self.phases,
                        artifacts.as_deref_mut(),
                    );
                }
                stream.pending.clear();
                stream.discarding = false;
            } else if !stream.discarding {
                let limit = if !is_stderr
                    && stream
                        .pending
                        .starts_with(ARTIFACT_MARKER_PREFIX.as_bytes())
                {
                    MAX_ARTIFACT_LINE_BYTES
                } else {
                    MAX_MARKER_LINE_BYTES
                };
                if stream.pending.len() < limit {
                    stream.pending.push(byte);
                } else {
                    stream.pending.clear();
                    stream.discarding = true;
                }
            }
        }
    }

    fn take_line(
        bytes: &[u8],
        read_at: DateTime<Utc>,
        phases: &mut Vec<AgentTaskGatePhase>,
        artifacts: Option<&mut Vec<GateTestArtifact>>,
    ) {
        let Ok(line) = std::str::from_utf8(bytes) else {
            return;
        };
        if let Some((artifacts, json)) = artifacts.zip(line.strip_prefix(ARTIFACT_MARKER_PREFIX)) {
            if artifacts.len() < 32
                && artifacts.iter().map(|a| a.contents.len()).sum::<usize>() + json.len()
                    <= 8 * 1024 * 1024
            {
                if let Ok(artifact) = serde_json::from_str::<GateTestArtifact>(json) {
                    artifacts.push(artifact);
                }
            }
        } else if phases.len() < MAX_GATE_PHASES {
            if let Some(mut phase) = parse_gate_phase_line(line) {
                phase.read_at = Some(read_at);
                phases.push(phase);
            }
        }
    }

    pub(crate) fn finish(&mut self) -> Vec<AgentTaskGatePhase> {
        let mut streams = [
            std::mem::take(&mut self.stdout),
            std::mem::take(&mut self.stderr),
        ];
        streams.sort_by_key(|stream| stream.read_at);
        for stream in streams {
            if let Some(read_at) = stream.read_at.filter(|_| !stream.discarding) {
                Self::take_line(&stream.pending, read_at, &mut self.phases, None);
            }
        }
        std::mem::take(&mut self.phases)
    }
}

/// The slowest phase of `phases`; the first one printed wins a tie.
pub fn slowest_gate_phase<'a>(
    phases: impl IntoIterator<Item = &'a AgentTaskGatePhase>,
) -> Option<&'a AgentTaskGatePhase> {
    phases.into_iter().fold(
        None,
        |slowest: Option<&AgentTaskGatePhase>, phase| match slowest {
            Some(current) if current.elapsed_ms >= phase.elapsed_ms => Some(current),
            _ => Some(phase),
        },
    )
}

/// One gate's recorded phases, read from a persisted gate report.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RecordedGatePhases {
    pub gate: String,
    pub phases: Vec<AgentTaskGatePhase>,
}

/// The phases of each gate in a persisted promotion report that recorded any.
pub fn recorded_gate_phases(promotion: &serde_json::Value) -> Vec<RecordedGatePhases> {
    promotion
        .get("deterministic_gates")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|gate| {
            let phases: Vec<AgentTaskGatePhase> =
                serde_json::from_value(gate.get("phases")?.clone()).ok()?;
            (!phases.is_empty()).then(|| RecordedGatePhases {
                gate: gate
                    .get("label")
                    .or_else(|| gate.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("gate")
                    .to_string(),
                phases,
            })
        })
        .collect()
}

/// `acceptance 3.6m` for the slowest phase across `gates`.
pub fn slowest_recorded_gate_phase_text(gates: &[RecordedGatePhases]) -> Option<String> {
    slowest_gate_phase(gates.iter().flat_map(|gate| &gate.phases))
        .map(|phase| format!("{} {}", phase.name, format_minutes(phase.elapsed_ms)))
}

/// Minutes with one decimal, as Cook summaries print durations (`3.6m`).
pub fn format_minutes(ms: u64) -> String {
    format!("{:.1}m", ms as f64 / 60_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnosis_summary_preserves_field_order_and_character_cap() {
        let fields = [
            "cause",
            "message",
            "detail",
            "reason",
            "summary",
            "remediation",
        ];
        let contents: serde_json::Value = fields
            .iter()
            .map(|field| ((*field).to_string(), serde_json::json!("é".repeat(1025))))
            .collect::<serde_json::Map<_, _>>()
            .into();
        let artifact = GateTestArtifact {
            reference: "diagnosis".to_string(),
            contents: contents.to_string(),
        };
        let expected: Vec<_> = fields
            .iter()
            .map(|field| format!("{field}: {}", "é".repeat(1024)))
            .collect();
        assert_eq!(artifact.diagnosis_summary(), expected);
    }

    #[test]
    fn gate_phase_lines_parse_only_the_documented_shape() {
        let phase = |name: &str, elapsed_ms| {
            Some(AgentTaskGatePhase {
                name: name.to_string(),
                elapsed_ms,
                read_at: None,
            })
        };
        assert_eq!(
            parse_gate_phase_line("homeboy-gate-phase name=tests seconds=109"),
            phase("tests", 109_000)
        );
        assert_eq!(
            parse_gate_phase_line("homeboy-gate-phase name=a.b_c-1 seconds=0.25\r"),
            phase("a.b_c-1", 250)
        );
        for malformed in [
            "homeboy-gate-phase name=tests",
            "homeboy-gate-phase name= seconds=1",
            "homeboy-gate-phase name=bad/name seconds=1",
            "homeboy-gate-phase name=tests seconds=-1",
            "homeboy-gate-phase name=tests seconds=1e3",
            "homeboy-gate-phase name=tests seconds=inf",
            "homeboy-gate-phase name=tests seconds=1.",
            "homeboy-gate-phase name=tests seconds=1 extra",
            "homeboy-gate-phase seconds=1 name=tests",
            "prefix homeboy-gate-phase name=tests seconds=1",
            &format!("homeboy-gate-phase name={} seconds=1", "x".repeat(65)),
        ] {
            assert_eq!(parse_gate_phase_line(malformed), None, "{malformed}");
        }
    }

    #[test]
    fn oversized_non_artifact_marker_stays_capped_at_256_bytes() {
        let mut collector = GatePhaseCollector::default();
        collector.push(b"homeboy-gate-phase name=tests seconds=", true);
        collector.push(&vec![b'1'; 256 - collector.stderr.pending.len()], true);
        assert_eq!(collector.stderr.pending.len(), 256);
        collector.push(b"1", true);
        assert!(collector.stderr.discarding);
        assert!(collector.stderr.pending.is_empty());
        collector.push(&vec![b'x'; 1024 * 1024], true);
        assert!(collector.stderr.pending.is_empty());
        collector.push(b"\nhomeboy-gate-phase name=recovered seconds=1\n", true);
        assert_eq!(collector.finish()[0].name, "recovered");
    }

    #[test]
    fn artifact_marker_has_a_separate_bounded_budget() {
        let artifact = GateTestArtifact {
            reference: "homeboy://run/test/artifact/large".into(),
            contents: "x".repeat(1024),
        };
        let line = format!(
            "{ARTIFACT_MARKER_PREFIX}{}\n",
            serde_json::to_string(&artifact).unwrap()
        );
        let mut collector = GatePhaseCollector::default();
        collector.push(line.as_bytes(), true);
        assert!(collector.artifacts.is_empty());
        for chunk in line.as_bytes().chunks(7) {
            collector.push(chunk, false);
        }
        assert_eq!(collector.artifacts, vec![artifact]);
        collector.push(ARTIFACT_MARKER_PREFIX.as_bytes(), false);
        collector.push(&vec![b'x'; MAX_ARTIFACT_LINE_BYTES], false);
        assert!(collector.stdout.discarding);
        assert!(collector.stdout.pending.is_empty());
    }

    #[test]
    fn gate_phase_collector_keeps_partial_lines_separate_and_shares_the_cap() {
        let mut collector = GatePhaseCollector::default();
        for index in (0..70).step_by(2) {
            collector.push(
                format!("homeboy-gate-phase name=p{index} seconds=").as_bytes(),
                false,
            );
            collector.push(
                format!("homeboy-gate-phase name=p{} seconds=", index + 1).as_bytes(),
                true,
            );
            collector.push(format!("{index}\n").as_bytes(), false);
            collector.push(format!("{}\n", index + 1).as_bytes(), true);
        }
        let streamed = collector.finish();
        assert_eq!(streamed.len(), MAX_GATE_PHASES);
        for (index, phase) in streamed.iter().enumerate() {
            assert_eq!(phase.name, format!("p{index}"));
            assert_eq!(phase.elapsed_ms, index as u64 * 1000);
            assert!(phase.read_at.is_some());
        }
        assert_eq!(slowest_gate_phase(&streamed).unwrap().name, "p63");
    }
}
