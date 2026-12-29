//! Identity-level comparison for ordinary Cook test commands. Counts validate
//! completeness; they are never used as a substitute for test identities.

use super::{
    AgentTaskGateFailedTest, AgentTaskGateReport, AgentTaskGateStatus, AgentTaskGateTermination,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::{fmt, sync::LazyLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestRunRefusal {
    DidNotFinish,
    GateSetupFailed,
    DidNotExecute,
    OutputTruncated,
    NoTestsMatched,
    SuiteSetupFailed,
    FailureCountMismatch { reported: u64, named: usize },
    PassedWithoutCountedTests,
    UnrecognizedResult,
}

impl fmt::Display for TestRunRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DidNotFinish => "test execution did not finish",
            Self::GateSetupFailed => "gate setup or workspace verification failed",
            Self::DidNotExecute => "test gate did not execute",
            Self::OutputTruncated => {
                "test output was truncated; failure identities may be incomplete"
            }
            Self::NoTestsMatched => "the test filter matched no tests",
            Self::SuiteSetupFailed => "the test suite did not build or set up",
            Self::FailureCountMismatch { reported, named } => {
                return write!(
                    f,
                    "the test output counted {reported} failures but named {named}"
                );
            }
            Self::PassedWithoutCountedTests => {
                "the test command passed without reporting any counted tests"
            }
            Self::UnrecognizedResult => "the test output did not establish a comparable result",
        })
    }
}

impl TestRunRefusal {
    pub(crate) fn shows_broken_base(self, failures: &TestFailures) -> bool {
        match self {
            Self::DidNotFinish
            | Self::GateSetupFailed
            | Self::DidNotExecute
            | Self::NoTestsMatched => false,
            Self::SuiteSetupFailed => true,
            _ => failures.failed > 0 || !failures.ids.is_empty() || failures.suite_setup_failed,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum TestRunner {
    Cargo,
    Vitest,
    Jest,
}

impl TestRunner {
    pub(crate) fn for_command(command: &str) -> Option<Self> {
        // Recognize direct suite invocations, including a setup prefix. Do not
        // replay opaque scripts or changed-since gates against an empty diff.
        if command.contains(super::lint_scope::COOK_BASE_SHA_PLACEHOLDER)
            || command.contains("--changed-since")
        {
            return None;
        }
        let last = command
            .split([';', '\n', '&'])
            .filter(|s| !s.trim().is_empty())
            .next_back()?;
        if last.contains('|') {
            return None;
        }
        let mut words = last.split_whitespace().peekable();
        while words
            .peek()
            .is_some_and(|word| word.contains('=') || matches!(*word, "npx" | "exec" | "env"))
        {
            words.next();
        }
        match words.next()? {
            "cargo" => {
                words.next_if(|word| word.starts_with('+'));
                (words.next() == Some("test")).then_some(Self::Cargo)
            }
            "vitest" => Some(Self::Vitest),
            "jest" => Some(Self::Jest),
            _ => None,
        }
    }

    pub(crate) fn failures(
        self,
        report: &AgentTaskGateReport,
    ) -> Result<TestFailures, TestRunRefusal> {
        use TestRunRefusal::*;
        if report.termination != AgentTaskGateTermination::Completed || report.signal.is_some() {
            return Err(DidNotFinish);
        }
        if report.environment_unavailable() || report.workspace_mutation.is_some() {
            return Err(GateSetupFailed);
        }
        let succeeded = report.status == AgentTaskGateStatus::Succeeded && report.exit_code == 0;
        if !succeeded && report.status != AgentTaskGateStatus::Failed {
            return Err(DidNotExecute);
        }
        if report.capture.stdout.truncated || report.capture.stderr.truncated {
            return Err(OutputTruncated);
        }
        let failures = self.parse(report);
        if succeeded && failures.failed == 0 && failures.passed > 0 {
            return Ok(failures);
        }
        if failures.reported && !failures.incomplete && !failures.selected_any() {
            return Err(NoTestsMatched);
        }
        let named = failures.ids.len();
        if !succeeded && !failures.incomplete && named > 0 && named as u64 == failures.failed {
            return Ok(failures);
        }
        if !succeeded && failures.suite_setup_failed {
            return Err(SuiteSetupFailed);
        }
        if named as u64 != failures.failed {
            return Err(FailureCountMismatch {
                reported: failures.failed,
                named,
            });
        }
        if succeeded && failures.failed == 0 {
            return Err(PassedWithoutCountedTests);
        }
        Err(UnrecognizedResult)
    }

    /// Whatever the output names, comparable or not.
    pub(crate) fn parse(self, report: &AgentTaskGateReport) -> TestFailures {
        let mut failures = TestFailures::default();
        // Vitest and Jest report to stderr in some modes. Preserve ordering
        // within each stream (in particular, Jest's suite headers).
        for stream in [&report.stdout, &report.stderr] {
            let stream = ANSI.replace_all(stream, "");
            self.parse_stream(&stream, &mut failures);
        }
        failures
    }

    fn parse_stream(self, stream: &str, failures: &mut TestFailures) {
        let mut suite = None;
        for line in stream.lines().map(str::trim) {
            match self {
                Self::Cargo => {
                    // `Running …` and the harness output can be on different
                    // streams. A duplicate identity is rejected by the count
                    // check rather than matched across ambiguous binaries.
                    if let Some(id) = line
                        .strip_prefix("test ")
                        .and_then(|s| s.strip_suffix(" ... FAILED"))
                    {
                        failures.ids.insert(id.to_owned());
                    }
                    // Tests and their children print `error:` lines too. Cargo
                    // prints its own verdict last, so the last one decides.
                    if line.starts_with("error:") {
                        failures.suite_setup_failed = line.starts_with("error: could not compile ");
                        failures.incomplete = match CARGO_FAILED_TARGETS.captures(line) {
                            // A target that crashed has no failed summary.
                            Some(targets) => targets[1]
                                .parse::<u64>()
                                .map_or(true, |count| count > failures.failed_targets),
                            None => {
                                !line.starts_with("error: test failed")
                                    && !line.starts_with("error: doctest failed")
                            }
                        };
                    }
                    if let Some(summary) = super::failure_evidence::cargo_test_summary(line) {
                        failures.passed += summary.passed;
                        failures.failed += summary.failed;
                        failures.failed_targets += u64::from(summary.failed > 0);
                        failures.ignored += summary.ignored;
                        failures.reported = true;
                    }
                }
                Self::Vitest | Self::Jest => {
                    failures.reported |= line.starts_with("No test files found")
                        || line.starts_with("No tests found");
                    if let Some(summary) = line
                        .strip_prefix("Tests:")
                        .or_else(|| line.strip_prefix("Tests "))
                    {
                        for capture in JS_COUNT.captures_iter(summary) {
                            let count = capture[1].parse::<u64>().unwrap_or_default();
                            match &capture[2] {
                                "passed" => failures.passed += count,
                                "failed" => failures.failed += count,
                                _ => {}
                            }
                        }
                    }
                    if let Some(header) = line.strip_prefix("FAIL ") {
                        suite = Some(JEST_DURATION.replace(header.trim(), ""));
                        if matches!(self, Self::Vitest) {
                            if header.contains(" > ") {
                                failures.ids.insert(header.trim().to_owned());
                            } else {
                                failures.incomplete = true;
                            }
                        }
                    }
                    if matches!(self, Self::Vitest) {
                        if line.contains("Unhandled Errors") {
                            failures.incomplete = true;
                        }
                        failures.suite_setup_failed |=
                            line.starts_with("failed to load config from ");
                    }
                    if matches!(self, Self::Jest) {
                        if let (Some(file), Some(id)) = (suite.as_deref(), line.strip_prefix('●'))
                        {
                            let id = id.trim();
                            if !id.is_empty() && id != "Test suite failed to run" {
                                failures.ids.insert(format!("{file} > {id}"));
                            } else {
                                failures.incomplete = true;
                                failures.suite_setup_failed |= id == "Test suite failed to run";
                            }
                        }
                    }
                }
            }
        }
    }
}

static ANSI: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap());
static CARGO_FAILED_TARGETS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^error: (\d+) targets? failed:").unwrap());
static JEST_DURATION: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r" \(\d+(?:\.\d+)? s\)$").unwrap());
static JS_COUNT: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(\d+) (passed|failed)\b").unwrap());

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct TestFailures {
    pub(crate) ids: BTreeSet<String>,
    pub(crate) passed: u64,
    failed: u64,
    #[serde(skip)]
    failed_targets: u64,
    #[serde(skip)]
    ignored: u64,
    #[serde(skip)]
    incomplete: bool,
    #[serde(skip)]
    suite_setup_failed: bool,
    /// The harness reported a result: with nothing selected, an empty filter.
    #[serde(skip)]
    reported: bool,
}

impl TestFailures {
    /// Only a measured empty selection has neither passes nor failure identities.
    pub(crate) fn no_tests_matched(&self) -> bool {
        self.passed == 0 && self.ids.is_empty()
    }

    fn selected_any(&self) -> bool {
        self.passed + self.failed + self.ignored > 0 || !self.ids.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CookTestDelta {
    pub base_sha: String,
    pub runner_exit_code: i32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub base_no_tests_matched: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_existing: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flaky: Vec<String>,
}

pub(crate) fn compare(
    base_sha: &str,
    measure_base: impl FnOnce() -> homeboy_core::Result<TestFailures>,
    runner: TestRunner,
    run: impl Fn() -> homeboy_core::Result<AgentTaskGateReport>,
    cancelled: impl Fn() -> bool,
) -> homeboy_core::Result<AgentTaskGateReport> {
    let run = || super::execution::without_failure_rerun(&run);
    let mut report = run()?;
    let first = runner.failures(&report);
    if first.as_ref().is_ok_and(|failures| failures.ids.is_empty()) {
        return Ok(report);
    }
    let base = measure_base()?;
    let base_no_tests_matched = base.no_tests_matched();
    let new_delta = |runner_exit_code| CookTestDelta {
        base_sha: base_sha.to_owned(),
        runner_exit_code,
        base_no_tests_matched,
        pre_existing: Vec::new(),
        flaky: Vec::new(),
    };
    let finish_refusal = |mut report: AgentTaskGateReport, refusal| {
        if base_no_tests_matched {
            let runner_exit_code = report
                .test_result
                .as_ref()
                .map_or(report.exit_code, |result| result.runner_exit_code);
            report.cook_test_delta = Some(new_delta(runner_exit_code));
            if refusal == TestRunRefusal::NoTestsMatched {
                reject_unproven_new_tests(&mut report, "The test command matched no tests on the base or the candidate; the change must add them.");
            } else if report.status == AgentTaskGateStatus::Succeeded {
                reject_unproven_new_tests(&mut report, "The base matched no tests and the candidate did not establish that the required tests ran and passed.");
            }
            super::placement::rebuild_terminal_step(&mut report);
        }
        report
    };
    let first = match first {
        Ok(first) => first,
        Err(refusal) => return Ok(finish_refusal(report, refusal)),
    };
    let new = first
        .ids
        .difference(&base.ids)
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut flaky = Vec::new();
    let mut final_failures = first;
    let mut regressions = new.clone();
    if !new.is_empty() && !report.verdict_final && !cancelled() {
        let rerun = super::verdict::without_reuse(run)?;
        match runner.failures(&rerun) {
            Ok(confirmed) if confirmed.passed > 0 || !confirmed.ids.is_empty() => {
                // A different new failure on the retry is still blocking.
                flaky = new
                    .difference(&confirmed.ids)
                    .map(|id| homeboy_core::redaction::redact_string(id))
                    .collect();
                regressions = confirmed.ids.difference(&base.ids).cloned().collect();
                final_failures = confirmed;
                report = rerun;
            }
            Err(TestRunRefusal::NoTestsMatched) if base_no_tests_matched => {}
            Err(refusal) if rerun.status != AgentTaskGateStatus::Succeeded => {
                return Ok(finish_refusal(rerun, refusal));
            }
            // A retry that reported no comparable tests cannot clear a failure.
            _ => {}
        }
    }
    let pre_existing = final_failures
        .ids
        .intersection(&base.ids)
        .map(|id| homeboy_core::redaction::redact_string(id))
        .collect::<Vec<_>>();
    if base_no_tests_matched
        || !pre_existing.is_empty()
        || !flaky.is_empty()
        || !regressions.is_empty()
    {
        report.cook_test_delta = Some(CookTestDelta {
            pre_existing,
            flaky,
            ..new_delta(report.exit_code)
        });
    }
    if regressions.is_empty() {
        if report.cook_test_delta.is_some() {
            report.status = AgentTaskGateStatus::Succeeded;
            report.exit_code = 0;
            report.failure_evidence = None;
            report.verdict_final = false;
            report.failing_statement = None;
        }
    } else {
        report.failing_statement = None;
        let evidence = report.failure_evidence.get_or_insert_with(|| {
            super::failure_evidence::gate_failure_evidence(
                &report.command.join(" "),
                report.exit_code,
                "",
                "",
                None,
            )
        });
        evidence.failed_tests = regressions
            .into_iter()
            .map(|id| AgentTaskGateFailedTest {
                id: homeboy_core::redaction::redact_string(&id),
                file: String::new(),
                message: String::new(),
                output: String::new(),
            })
            .collect();
        evidence.summary = format!(
            "Newly failing tests:\n{}",
            super::failure_evidence::failed_tests_feedback(&evidence.failed_tests)
        );
        evidence.agent_feedback = evidence.summary.clone();
        evidence.stdout_tail.clear();
        evidence.stderr_tail.clear();
    }
    super::placement::rebuild_terminal_step(&mut report);
    Ok(report)
}

fn reject_unproven_new_tests(report: &mut AgentTaskGateReport, message: &str) {
    report.status = AgentTaskGateStatus::Failed;
    if report.exit_code == 0 {
        report.exit_code = 1;
    }
    report.failing_statement = None;
    let mut evidence = super::failure_evidence::gate_failure_evidence(
        &report.command.join(" "),
        report.exit_code,
        "",
        "",
        None,
    );
    evidence.summary = message.to_owned();
    evidence.agent_feedback = message.to_owned();
    report.failure_evidence = Some(evidence);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn report(exit: i32, stderr: &str) -> AgentTaskGateReport {
        AgentTaskGateReport::new(
            "gate-1",
            vec![],
            exit,
            "",
            stderr,
            None,
            super::super::AgentTaskGateVisibility::Visible,
            super::super::AgentTaskGateRevealPolicy::FullEvidence,
            Default::default(),
        )
    }

    #[test]
    fn cargo_compares_completed_suites_whatever_their_tests_print() {
        const RED: &str = "test a ... ok\ntest b ... FAILED\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        const GREEN: &str = "test a ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        const NOISE: &str = "error: the branch 'task' is not fully merged\n";
        const CLOSING: &str = "error: test failed, to rerun pass `--lib`\n";
        const COMPILE: &str = "error: expected `;`\nerror: could not compile `x` (lib test) due to 1 previous error\n";
        for (case, exit, output, expected) in [
            (
                "noise beside a real failure",
                101,
                format!("{NOISE}{RED}{CLOSING}"),
                Some(vec!["b"]),
            ),
            (
                "noise in a green suite",
                0,
                format!("{NOISE}{GREEN}"),
                Some(vec![]),
            ),
            (
                "every failed target reported",
                101,
                format!("{RED}{CLOSING}error: 1 target failed:\n    `--lib`"),
                Some(vec!["b"]),
            ),
            (
                "a second target crashed",
                101,
                format!("{RED}{CLOSING}{CLOSING}error: 2 targets failed:\n    `--lib`"),
                None,
            ),
            ("compile failure", 101, COMPILE.to_owned(), None),
            (
                "compile failure after a red suite",
                101,
                format!("{RED}{CLOSING}{COMPILE}"),
                None,
            ),
        ] {
            let ids = TestRunner::Cargo
                .failures(&report(exit, &output))
                .ok()
                .map(|failures| failures.ids.into_iter().collect::<Vec<_>>());
            assert_eq!(
                ids,
                expected.map(|ids| ids.into_iter().map(String::from).collect()),
                "{case}"
            );
        }
    }

    #[test]
    fn each_refused_test_run_has_its_own_reason() {
        use TestRunRefusal::*;
        let mut truncated = report(101, "partial output");
        truncated.capture.stderr.truncated = true;
        for (report, reason) in [
            (report(101, "error: could not compile `fixture`"), SuiteSetupFailed),
            (report(101, "test fixture ... FAILED\ntest result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"), FailureCountMismatch { reported: 2, named: 1 }),
            (truncated, OutputTruncated),
            (report(0, "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s"), NoTestsMatched),
            (report(0, ""), PassedWithoutCountedTests),
            (report(101, "error: an unexpected diagnostic"), UnrecognizedResult),
        ] {
            assert_eq!(TestRunner::Cargo.failures(&report).unwrap_err(), reason);
        }
    }

    #[test]
    fn jest_qualifies_names_and_rejects_mixed_setup_failures() {
        let text = "FAIL a.test.js (6.234 s)\n  ● nested › same name\nFAIL b.test.js\n  ● nested › same name\nTests: 2 failed, 1 passed, 3 total";
        let result = TestRunner::Jest.failures(&report(1, text)).unwrap();
        assert_eq!(
            result.ids.into_iter().collect::<Vec<_>>(),
            [
                "a.test.js > nested › same name",
                "b.test.js > nested › same name"
            ]
        );
        assert!(TestRunner::Jest
            .failures(&report(
                1,
                &format!("{text}\nFAIL c.test.js\n  ● Test suite failed to run")
            ))
            .is_err());
    }

    #[test]
    fn vitest_new_failure_clears_on_one_comparable_retry() {
        let base = TestRunner::Vitest
            .failures(&report(
                1,
                "FAIL a.test.ts > inherited\nTests 1 failed | 2 passed (3)",
            ))
            .unwrap();
        let calls = Cell::new(0);
        let result = compare("base", || Ok(base.clone()), TestRunner::Vitest, || {
            let text = if calls.get() == 0 {
                "\x1b[31mFAIL\x1b[0m a.test.ts > inherited\nFAIL b.test.ts > transient\nTests 2 failed | 1 passed (3)"
            } else {
                "FAIL a.test.ts > inherited\nTests 1 failed | 2 passed (3)"
            };
            calls.set(calls.get() + 1);
            Ok(report(1, text))
        }, || false).unwrap();
        assert_eq!(calls.get(), 2);
        assert_eq!(result.status, AgentTaskGateStatus::Succeeded);
        let delta = result.cook_test_delta.unwrap();
        assert_eq!(delta.pre_existing, ["a.test.ts > inherited"]);
        assert_eq!(delta.flaky, ["b.test.ts > transient"]);

        // #21228: a failure declared final is not confirmed by a second run.
        calls.set(0);
        let result = compare(
            "base",
            || Ok(base),
            TestRunner::Vitest,
            || {
                calls.set(calls.get() + 1);
                let mut report = report(
                    1,
                    "FAIL b.test.ts > confirmed\nTests 1 failed | 2 passed (3)",
                );
                report.verdict_final = true;
                Ok(report)
            },
            || false,
        )
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(result.status, AgentTaskGateStatus::Failed);
        assert!(result.verdict_final);
    }
}
