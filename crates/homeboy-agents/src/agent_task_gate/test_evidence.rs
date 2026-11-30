use std::sync::LazyLock;

use homeboy_engine_primitives::test_execution::TestExecutionOutcome;
use regex::Regex;

use super::failure_evidence::cargo_test_summary;
use super::AgentTaskGateReport;

#[derive(Clone, Copy)]
pub(crate) struct GateTestEvidence {
    pub outcome: Option<TestExecutionOutcome>,
    pub counts: Option<GateTestCounts>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct GateTestCounts {
    pub total: u64,
    pub passed: u64,
    pub failed: u64,
    pub ignored: Option<u64>,
}

impl AgentTaskGateReport {
    /// Classify the retained evidence, not the name or exit status of the
    /// command. A zero exit without structured evidence stays unconfirmed.
    pub(crate) fn test_evidence(&self) -> GateTestEvidence {
        use TestExecutionOutcome::*;

        let lines = || {
            self.stdout
                .lines()
                .chain(self.stderr.lines())
                .map(str::trim)
        };
        let counts = parsed_counts(lines()).or_else(|| {
            self.test_result.as_ref().map(|result| GateTestCounts {
                total: result.total,
                passed: result.passed,
                failed: result.failed,
                // The Cargo selection receipt does not report ignored tests.
                ignored: None,
            })
        });
        let counted = counts.map(
            |counts| match (counts.passed, counts.failed, counts.ignored) {
                (_, 1.., _) => Failed,
                (1.., 0, _) => Passed,
                (0, 0, Some(1..)) => Skipped,
                _ => Unknown,
            },
        );
        // Parsed pass/fail counts outrank text heuristics: a stray
        // `Skipped:` line must not demote 500 passed / 0 failed.
        let outcome = self
            .test_execution_outcome
            .or_else(|| counted.filter(|outcome| *outcome != Unknown))
            .or_else(|| lines().filter_map(reported_non_execution).next())
            .or(counted);
        GateTestEvidence { outcome, counts }
    }
}

pub(crate) fn command_success_label(outcome: Option<TestExecutionOutcome>) -> &'static str {
    use TestExecutionOutcome::*;
    match outcome {
        Some(Passed) => "tests passed",
        Some(Failed) => "command succeeded; tests reported failures",
        Some(Skipped) => "command succeeded; test execution reported skipped",
        Some(Deferred) => "command succeeded; test execution deferred",
        Some(TimedOut) => "command succeeded; test execution timed out",
        Some(Cancelled) => "command succeeded; test execution cancelled",
        Some(Unknown) | None => "command succeeded; test execution not confirmed",
    }
}

static NON_EXECUTION_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(skip(?:ped|ping)?|deferred)\s*:|(skipping)\s+(?:[\w.-]+\s+)*(?:tests?|smoke)\b|(?:[\w.-]+\s+)*(?:tests?|test suite|smoke|test execution)\s*:?\s+(?:(?:was|were|is)\s+)?(skipped|deferred|unknown|not run)\b)",
    )
    .expect("valid test disposition regex")
});

fn reported_non_execution(line: &str) -> Option<TestExecutionOutcome> {
    let parts = NON_EXECUTION_LINE.captures(line)?;
    let disposition = parts
        .get(1)
        .or_else(|| parts.get(3))
        .or_else(|| parts.get(2))?
        .as_str();
    Some(if disposition.eq_ignore_ascii_case("deferred") {
        TestExecutionOutcome::Deferred
    } else if disposition.eq_ignore_ascii_case("unknown") {
        TestExecutionOutcome::Unknown
    } else {
        TestExecutionOutcome::Skipped
    })
}

/// Parse the Homeboy test adapter's aggregate line:
/// `[test-results] Total: N, Passed: N, Failed: N, Skipped: N`.
/// Returns the last such line when the counts are self-consistent.
pub(crate) fn adapter_test_results<'a>(
    lines: impl IntoIterator<Item = &'a str>,
) -> Option<GateTestCounts> {
    let line = lines
        .into_iter()
        .map(str::trim)
        .filter(|line| line.starts_with("[test-results] "))
        .last()?;
    let rest = line.strip_prefix("[test-results] Total: ")?;
    let (total, rest) = rest.split_once(", Passed: ")?;
    let (passed, rest) = rest.split_once(", Failed: ")?;
    let (failed, skipped) = rest.split_once(", Skipped: ")?;
    let counts = counts(
        passed.parse().ok()?,
        failed.parse().ok()?,
        skipped.parse().ok()?,
    )?;
    (counts.total == total.parse::<u64>().ok()?).then_some(counts)
}

fn parsed_counts<'a>(lines: impl Iterator<Item = &'a str> + Clone) -> Option<GateTestCounts> {
    // Prefer the adapter's aggregate over individual harness summaries it wraps.
    if let Some(counts) = adapter_test_results(lines.clone()) {
        return Some(counts);
    }
    let (passed, failed, ignored) = lines
        .filter_map(|line| cargo_test_summary(line))
        .map(|summary| Some((summary.passed, summary.failed, summary.ignored)))
        .reduce(|left, right| {
            let (p, f, i) = left?;
            let (passed, failed, ignored) = right?;
            Some((
                p.checked_add(passed)?,
                f.checked_add(failed)?,
                i.checked_add(ignored)?,
            ))
        })??;
    counts(passed, failed, ignored)
}

fn counts(passed: u64, failed: u64, ignored: u64) -> Option<GateTestCounts> {
    Some(GateTestCounts {
        total: passed.checked_add(failed)?.checked_add(ignored)?,
        passed,
        failed,
        ignored: Some(ignored),
    })
}
