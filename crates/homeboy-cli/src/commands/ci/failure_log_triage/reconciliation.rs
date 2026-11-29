use serde::{Deserialize, Serialize};

const MARKER: &str = "HOMEBOY_RECONCILIATION_V1 ";

fn terminal_status(status: &str) -> bool {
    matches!(
        status,
        "timeout"
            | "fail"
            | "error"
            | "invalid_evidence"
            | "no_comparable_evidence"
            | "no_measurement"
    )
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct ReconciliationFailure {
    pub command: String,
    pub status: String,
    pub verdict: String,
    pub phase: String,
    pub budget_seconds: Option<u64>,
    pub artifact: String,
}

impl ReconciliationFailure {
    pub(super) fn from_log(log: &str) -> Option<Self> {
        log.lines().rev().find_map(|line| {
            let line = line.split_once(' ').map_or(line, |(prefix, rest)| {
                if prefix.contains('T') && prefix.ends_with('Z') {
                    rest
                } else {
                    line
                }
            });
            let payload = line.strip_prefix(MARKER)?;
            if payload.len() > 4096 {
                return None;
            }
            let report: Self = serde_json::from_str(payload).ok()?;
            let safe = |value: &str, max, extra: &str| {
                value.len() <= max
                    && value.bytes().all(|b| {
                        b.is_ascii_alphanumeric()
                            || b"._-".contains(&b)
                            || extra.as_bytes().contains(&b)
                    })
            };
            (terminal_status(&report.status)
                && terminal_status(&report.verdict)
                && safe(&report.command, 160, " ?")
                && safe(&report.phase, 80, "")
                && safe(&report.artifact, 180, "*"))
            .then_some(report)
        })
    }

    pub(super) fn retry_hint(&self) -> &'static str {
        if self.status == "timeout" {
            "Reduce the selected workload or review the timeout budget, then rerun the workflow."
        } else {
            "Repair the failed phase, then rerun the workflow."
        }
    }
}
