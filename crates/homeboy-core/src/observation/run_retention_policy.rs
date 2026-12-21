//! Age floors for terminal-run retention, shared by run and artifact cleanup.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::RunStatus;

/// Age floor, in days, for the high-volume internal run kinds.
pub const INTERNAL_RUN_KIND_AGE_DAYS: i64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunAgeMatch {
    Kind(&'static str),
    Status(RunStatus),
}

/// Matching floors can only shorten the configured window. When two rules
/// match, the shorter window wins (e.g. a passed CLI invocation).
const TERMINAL_RUN_AGE_FLOORS: &[(RunAgeMatch, i64)] = &[
    (
        RunAgeMatch::Kind("cli-invocation"),
        INTERNAL_RUN_KIND_AGE_DAYS,
    ),
    (RunAgeMatch::Kind("cleanup"), INTERNAL_RUN_KIND_AGE_DAYS),
    (
        RunAgeMatch::Kind("cleanup.artifacts"),
        INTERNAL_RUN_KIND_AGE_DAYS,
    ),
    (RunAgeMatch::Kind("daemon-pass"), INTERNAL_RUN_KIND_AGE_DAYS),
    (RunAgeMatch::Status(RunStatus::Pass), 7),
];

/// The effective age policy for one retention pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRunAgePolicy {
    /// Configured `retention.terminal_run_days`, or the operator override.
    pub default_days: i64,
    /// `true` when an operator passed `--older-than-days`, bypassing all floors.
    pub operator_override: bool,
}

/// Resolved `finished_at` cutoffs for one retention pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRunCutoffs {
    default_before: String,
    floors: Vec<(RunAgeMatch, String)>,
}

/// Stable keyset position, independent of whether the run still exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRunPosition {
    pub finished_at: String,
    pub id: String,
}

impl TerminalRunAgePolicy {
    /// Policy using the configured window plus the floors.
    pub fn configured(default_days: i64) -> Self {
        Self {
            default_days,
            operator_override: false,
        }
    }

    /// An explicit operator `--older-than-days` wins for every run.
    pub fn resolve(configured_days: i64, operator_days: Option<i64>) -> Self {
        match operator_days {
            Some(days) => Self {
                default_days: days,
                operator_override: true,
            },
            None => Self::configured(configured_days),
        }
    }

    /// `finished_at` cutoffs relative to `now`.
    pub fn cutoffs(&self, now: DateTime<Utc>) -> TerminalRunCutoffs {
        let before = |days: i64| (now - Duration::days(days)).to_rfc3339();
        let floors = TERMINAL_RUN_AGE_FLOORS
            .iter()
            .filter(|(_, days)| !self.operator_override && *days < self.default_days)
            .map(|(matcher, days)| (*matcher, before(*days)))
            .collect();
        TerminalRunCutoffs {
            default_before: before(self.default_days),
            floors,
        }
    }
}

impl TerminalRunCutoffs {
    /// Build the run-age predicate once for both cleanup queries. `run` is
    /// the SQL alias, and `finished_at` is a trusted SQL column/expression.
    pub(crate) fn sql_predicate<'a>(
        &'a self,
        run: &str,
        finished_at: &str,
        values: &mut Vec<Option<&'a str>>,
    ) -> String {
        // Give SQLite a range on (status, finished_at) before it applies the
        // floors. Nothing newer than the latest cutoff can be eligible.
        let latest = self
            .floors
            .iter()
            .map(|(_, before)| before.as_str())
            .max()
            .unwrap_or(&self.default_before);
        values.push(Some(latest));
        let bound = format!("{finished_at} < ?{}", values.len());
        if self.floors.is_empty() {
            return bound;
        }

        values.push(Some(&self.default_before));
        let mut clauses = vec![format!("{finished_at} < ?{}", values.len())];
        for (matcher, before) in &self.floors {
            let (column, label) = match matcher {
                RunAgeMatch::Kind(kind) => ("kind", *kind),
                RunAgeMatch::Status(status) => ("status", status.as_str()),
            };
            values.push(Some(label));
            values.push(Some(before));
            clauses.push(format!(
                "({run}.{column} = ?{} AND {finished_at} < ?{})",
                values.len() - 1,
                values.len()
            ));
        }
        format!("{bound} AND ({})", clauses.join(" OR "))
    }
}
