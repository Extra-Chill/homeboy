//! Required-check verification for CI-deferred Cooks.
use crate::git::GhClient;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CookCiEvidence {
    pub status: String,
    pub head_sha: String,
    pub checks: Vec<Value>,
    pub feedback: Vec<String>,
}

/// The pull request facts that decide CI classification before any check is
/// read: GitHub never runs `pull_request` workflows for a conflicting PR, and a
/// merged or closed PR has no CI left to wait for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookPrState {
    /// GitHub's `state`: `open` or `closed`.
    pub state: String,
    pub merged: bool,
    /// `None` while GitHub is still computing mergeability.
    pub mergeable: Option<bool>,
    /// GitHub's `mergeable_state` (`clean`, `dirty`, `blocked`, `unknown`, ...).
    pub mergeable_state: String,
    pub base_ref: String,
    pub head_sha: String,
}

impl CookPrState {
    fn conflicting(&self) -> bool {
        self.mergeable == Some(false) || self.mergeable_state.eq_ignore_ascii_case("dirty")
    }
}

/// Seam for tests and alternative GitHub transports. Checks must belong to the
/// returned head SHA and include only required checks (all checks if unavailable).
pub trait CookCiSource {
    fn pull(&self, pr_url: &str) -> Result<CookPrState>;
    fn checks(&self, pr_url: &str) -> Result<(String, Vec<Value>)>;
    /// Failure excerpt of a failing check's log, when the transport can read
    /// it. The excerpt is what the next Cook attempt receives as CI feedback.
    fn log_excerpt(&self, _pr_url: &str, _check: &Value) -> Result<Option<String>> {
        Ok(None)
    }
    /// Re-run checks that ended for infrastructure reasons (cancelled, timed
    /// out). These outcomes say nothing about the candidate.
    fn rerun(&self, _pr_url: &str, _checks: &[Value]) -> Result<()> {
        Ok(())
    }
}

/// Lines and bytes of a failing check's log kept as CI feedback.
pub const LOG_EXCERPT_MAX_LINES: usize = 60;
pub const LOG_EXCERPT_MAX_BYTES: usize = 6_000;

/// Characters kept of one log line; JSON test events embed whole captures.
const LOG_EXCERPT_MAX_LINE_CHARS: usize = 400;

/// Why a log line identifies a failure, which decides its context window and
/// its claim on the excerpt budget: variants are listed most important first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FailureLine {
    /// A failed test (`FAIL [`, `"event":"failed"`, `... FAILED`, `---- t stdout ----`):
    /// the lines after it are the test's captured panic or stdout.
    Test,
    /// A panic, stack overflow or compiler diagnostic.
    Diagnostic,
    /// A workflow `::error` or `##[error]` annotation at the start of a line.
    /// Workflow script source that merely echoes one is not an annotation.
    Annotation,
    /// The run's verdict (`test result: FAILED`, `N passed; M failed`).
    Summary,
}

impl FailureLine {
    /// Lines of context kept before and after a matched line.
    fn context(self, line: &str) -> (usize, usize) {
        match self {
            // A JSON test event carries its captured output inline.
            Self::Test if line.starts_with('{') => (0, 0),
            Self::Test => (1, 8),
            Self::Diagnostic => (2, 3),
            Self::Annotation | Self::Summary => (0, 0),
        }
    }
}

fn classify_failure_line(line: &str) -> Option<FailureLine> {
    let trimmed = line.trim_start();
    let test = ["FAIL ", "SIGABRT [", "SIGSEGV [", "TIMEOUT ["]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
        || line.contains("\"event\":\"failed\"")
        || (trimmed.starts_with("test ") && trimmed.ends_with(" FAILED"))
        || (trimmed.starts_with("---- ") && trimmed.ends_with(" ----"));
    if test {
        return Some(FailureLine::Test);
    }
    if trimmed.starts_with("test result: FAILED")
        || (line.contains("FAILED.") && line.contains(" passed;") && line.contains(" failed"))
        || (line.contains(" tests run: ") && line.contains(" failed"))
    {
        return Some(FailureLine::Summary);
    }
    if line.contains("panicked at")
        || line.contains("has overflowed its stack")
        || trimmed.starts_with("error[E")
        || trimmed.starts_with("error:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("fatal:")
        || trimmed.starts_with("Traceback ")
        || trimmed.starts_with("assertion failed")
    {
        return Some(FailureLine::Diagnostic);
    }
    (trimmed.starts_with("::error") || trimmed.starts_with("##[error]"))
        .then_some(FailureLine::Annotation)
}

/// A log line without its GitHub Actions timestamp, ANSI colors or trailing
/// whitespace, capped at [`LOG_EXCERPT_MAX_LINE_CHARS`].
fn normalize_log_line(line: &str) -> String {
    let line = split_actions_timestamp(line).unwrap_or(line);
    let mut clean = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if c != '\u{feff}' {
            clean.push(c);
        }
    }
    let clean = clean.trim_end();
    match clean.char_indices().nth(LOG_EXCERPT_MAX_LINE_CHARS) {
        Some((cut, _)) => format!("{}…", &clean[..cut]),
        None => clean.to_owned(),
    }
}

/// The lines of `log` that identify the failure, each with a little context,
/// within [`LOG_EXCERPT_MAX_LINES`] and [`LOG_EXCERPT_MAX_BYTES`]. The budget
/// is filled by priority: the summary verdict first, then failed tests with
/// their captured output, then panics, stack overflows and compiler errors,
/// then workflow error annotations, so early noise cannot push a real failure
/// out. The excerpt keeps log order; repeated lines are kept once and skipped
/// regions are marked `...`. A log with no such line yields its tail, because
/// post-job cleanup is noise only when a failure line exists to show instead.
pub fn failure_log_excerpt(log: &str) -> Option<String> {
    let lines = log
        .lines()
        .map(normalize_log_line)
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    select_failure_lines(&lines).or_else(|| log_tail(&lines))
}

/// Extract actionable output from `gh run view --job … --log-failed`. When
/// gh can't map steps it emits the whole job as `UNKNOWN STEP`. Only fall back
/// to a tail when gh actually identified the output as part of a failed step.
pub fn failed_steps_log_excerpt(log: &str) -> Option<String> {
    let mut lines = Vec::new();
    let mut mapped = Vec::new();
    for line in log.lines() {
        let (step, text) = split_gh_log_line(line).unwrap_or(("UNKNOWN STEP", line));
        let text = normalize_log_line(text);
        if text.trim().is_empty() {
            continue;
        }
        if !step.is_empty() && step != "UNKNOWN STEP" {
            mapped.push(format!("{step}: {}", text.trim_start()));
        }
        lines.push(text);
    }
    select_failure_lines(&lines).or_else(|| log_tail(&mapped))
}

fn split_gh_log_line(line: &str) -> Option<(&str, &str)> {
    let (_, rest) = line.split_once('\t')?;
    let (step, body) = rest.split_once('\t')?;
    Some((step, split_actions_timestamp(body)?))
}

fn split_actions_timestamp(line: &str) -> Option<&str> {
    // `2026-01-01T00:00:00.0000000Z message` (the first line may have a BOM).
    let (stamp, text) = line.trim_start_matches('\u{feff}').split_once(' ')?;
    (stamp.len() >= 20 && stamp.ends_with('Z') && stamp.as_bytes().get(10) == Some(&b'T'))
        .then_some(text)
}

fn select_failure_lines(lines: &[String]) -> Option<String> {
    let classes = lines
        .iter()
        .map(|line| classify_failure_line(line))
        .collect::<Vec<_>>();
    if classes.iter().all(Option::is_none) {
        return None;
    }
    let mut selected = std::collections::BTreeSet::new();
    // A repeated failure line (nextest replays `FAIL` in its summary) adds no
    // context of its own.
    let mut anchors = std::collections::HashSet::new();
    for tier in [
        FailureLine::Summary,
        FailureLine::Test,
        FailureLine::Diagnostic,
        FailureLine::Annotation,
    ] {
        for (index, _) in classes
            .iter()
            .enumerate()
            .filter(|(_, class)| **class == Some(tier))
        {
            if !anchors.insert(lines[index].trim()) {
                continue;
            }
            let (before, after) = tier.context(&lines[index]);
            let window = index.saturating_sub(before)..=(index + after).min(lines.len() - 1);
            // The whole window when it fits, else the matched line alone.
            for candidate in [window, index..=index] {
                let mut grown = selected.clone();
                grown.extend(candidate.filter(|&i| i == index || !is_passing_line(&lines[i])));
                if fits_excerpt_budget(&render_excerpt(lines, &grown)) {
                    selected = grown;
                    break;
                }
            }
        }
    }
    log_tail(&render_excerpt(lines, &selected))
}

fn is_passing_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("PASS ")
        || line.starts_with("ok ")
        || (line.starts_with("test ") && line.ends_with(" ... ok"))
        || (line.starts_with('{')
            && ["\"event\":\"ok\"", "\"event\":\"started\""]
                .iter()
                .any(|event| line.contains(event)))
}

/// The selected lines in log order, each distinct line once, with `...`
/// wherever lines were skipped between them.
fn render_excerpt<'a>(
    lines: &'a [String],
    selected: &std::collections::BTreeSet<usize>,
) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    let mut excerpt = Vec::new();
    let mut previous: Option<usize> = None;
    for &index in selected {
        if !seen.insert(lines[index].trim()) {
            continue;
        }
        if previous.is_some_and(|previous| index > previous + 1) {
            excerpt.push("...");
        }
        excerpt.push(lines[index].as_str());
        previous = Some(index);
    }
    excerpt
}

fn fits_excerpt_budget(excerpt: &[&str]) -> bool {
    excerpt.len() <= LOG_EXCERPT_MAX_LINES
        && excerpt.iter().map(|line| line.len() + 1).sum::<usize>() <= LOG_EXCERPT_MAX_BYTES + 1
}

/// The last [`LOG_EXCERPT_MAX_LINES`] lines within [`LOG_EXCERPT_MAX_BYTES`].
fn log_tail<S: AsRef<str>>(lines: &[S]) -> Option<String> {
    let start = lines.len().saturating_sub(LOG_EXCERPT_MAX_LINES);
    let mut excerpt = lines[start..]
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join("\n");
    if excerpt.len() > LOG_EXCERPT_MAX_BYTES {
        let mut cut = excerpt.len() - LOG_EXCERPT_MAX_BYTES;
        while !excerpt.is_char_boundary(cut) {
            cut += 1;
        }
        excerpt = excerpt[cut..].to_string();
    }
    Some(excerpt).filter(|excerpt| !excerpt.trim().is_empty())
}

/// Whether a check state is an infrastructure outcome rather than a verdict.
pub fn is_infrastructure_state(state: &str) -> bool {
    matches!(
        state.to_ascii_uppercase().as_str(),
        "CANCELLED" | "TIMED_OUT" | "STARTUP_FAILURE"
    )
}

/// Whether a check state is a red verdict on the candidate.
pub fn is_failure_state(state: &str) -> bool {
    matches!(
        state.to_ascii_uppercase().as_str(),
        "FAILURE" | "ERROR" | "ACTION_REQUIRED"
    )
}

/// `(host, owner, repo, number)` of a GitHub pull request URL.
fn parse_pr_url(pr_url: &str) -> Result<(String, String, String, String)> {
    let parts: Vec<_> = pr_url
        .strip_prefix("https://")
        .unwrap_or("")
        .trim_end_matches('/')
        .split('/')
        .collect();
    if parts.len() != 5 || parts[3] != "pull" || parts[4].parse::<u64>().is_err() {
        return Err(Error::internal_unexpected("expected GitHub PR URL"));
    }
    Ok((
        parts[0].to_owned(),
        parts[1].to_owned(),
        parts[2].to_owned(),
        parts[4].to_owned(),
    ))
}

pub struct GithubCookCi;

impl GithubCookCi {
    fn client(pr_url: &str) -> Result<(GhClient, String)> {
        let (host, owner, repo, _) = parse_pr_url(pr_url)?;
        let client = GhClient::from_repo_arg(&format!("{host}/{owner}/{repo}"))?;
        Ok((client, format!("repos/{owner}/{repo}")))
    }
}

impl CookCiSource for GithubCookCi {
    fn log_excerpt(&self, pr_url: &str, check: &Value) -> Result<Option<String>> {
        // A GitHub Actions check run id is its job id.
        let Some(id) = check["id"]
            .as_u64()
            .filter(|_| check["app"] == "github-actions")
        else {
            return Ok(None);
        };
        let (client, repo) = Self::client(pr_url)?;
        let log = client.api_bytes(&format!("{repo}/actions/jobs/{id}/logs"))?;
        Ok(failure_log_excerpt(&String::from_utf8_lossy(&log)))
    }

    fn rerun(&self, pr_url: &str, checks: &[Value]) -> Result<()> {
        let (client, repo) = Self::client(pr_url)?;
        for check in checks {
            let Some(id) = check["id"].as_u64() else {
                continue;
            };
            let path = if check["app"] == "github-actions" {
                format!("{repo}/actions/jobs/{id}/rerun")
            } else {
                format!("{repo}/check-runs/{id}/rerequest")
            };
            client.run(&["api".into(), "--method".into(), "POST".into(), path])?;
        }
        Ok(())
    }

    fn pull(&self, pr_url: &str) -> Result<CookPrState> {
        let (host, owner, repo, number) = parse_pr_url(pr_url)?;
        let client = GhClient::from_repo_arg(&format!("{host}/{owner}/{repo}"))?;
        let pr: Value = client.api_json(&format!("repos/{owner}/{repo}/pulls/{number}"))?;
        let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
        Ok(CookPrState {
            state: text(&pr["state"]),
            merged: pr["merged"].as_bool().unwrap_or(false) || !pr["merged_at"].is_null(),
            mergeable: pr["mergeable"].as_bool(),
            mergeable_state: text(&pr["mergeable_state"]),
            base_ref: text(&pr["base"]["ref"]),
            head_sha: text(&pr["head"]["sha"]),
        })
    }

    fn checks(&self, pr_url: &str) -> Result<(String, Vec<Value>)> {
        let (host, owner, repo_name, number) = parse_pr_url(pr_url)?;
        let client = GhClient::from_repo_arg(&format!("{host}/{owner}/{repo_name}"))?;
        let head = || -> Result<String> {
            let raw = client.run(&[
                "pr".into(),
                "view".into(),
                pr_url.into(),
                "--json".into(),
                "headRefOid".into(),
            ])?;
            let value: Value = serde_json::from_str(&raw)
                .map_err(|e| Error::internal_unexpected(e.to_string()))?;
            value["headRefOid"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| Error::internal_unexpected("PR has no head SHA"))
        };
        let sha = head()?;
        let repo = format!("repos/{owner}/{repo_name}");
        let pr: Value = client.api_json(&format!("{repo}/pulls/{number}"))?;
        let base = pr["base"]["ref"]
            .as_str()
            .ok_or_else(|| Error::internal_unexpected("PR missing base"))?;
        let required = client.branch_check_policy(base)?.required_checks;
        let mut checks = Vec::new();
        for page in 1.. {
            let result: Value = client.api_json(&format!(
                "{repo}/commits/{sha}/check-runs?filter=latest&per_page=100&page={page}"
            ))?;
            let runs = result["check_runs"]
                .as_array()
                .ok_or_else(|| Error::internal_unexpected("missing check runs"))?;
            for run in runs {
                let summary = [&run["output"]["title"], &run["output"]["summary"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                checks.push(serde_json::json!({
                    "name": run["name"],
                    "state": if run["status"] == "completed" { &run["conclusion"] } else { &run["status"] },
                    "link": run["html_url"],
                    "id": run["id"],
                    "app": run["app"]["slug"],
                    "summary": summary,
                }));
            }
            if runs.len() < 100 {
                break;
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for page in 1.. {
            let statuses: Vec<Value> = client.api_json(&format!(
                "{repo}/commits/{sha}/statuses?per_page=100&page={page}"
            ))?;
            for status in &statuses {
                if seen.insert(status["context"].as_str().unwrap_or("").to_owned()) {
                    checks.push(serde_json::json!({"name":status["context"], "state":status["state"], "link":status["target_url"]}));
                }
            }
            if statuses.len() < 100 {
                break;
            }
        }
        if !required.is_empty() {
            checks.retain(|c| {
                c["name"]
                    .as_str()
                    .is_some_and(|name| required.contains(name))
            });
            for name in required {
                if !checks.iter().any(|c| c["name"] == name) {
                    checks.push(serde_json::json!({"name":name,"state":"pending"}));
                }
            }
        }
        if head()? != sha {
            return Err(Error::internal_unexpected(
                "PR head changed while polling CI; poll again",
            ));
        }
        Ok((sha, checks))
    }
}

/// Classify a CI-deferred Cook's PR. PR state wins over checks: a merged PR is
/// verified, a closed unmerged PR is terminal (`pr_closed`), and a conflicting
/// PR fails the CI gate because GitHub will not run CI until it is resolved.
pub fn poll_cook_ci(source: &dyn CookCiSource, pr_url: &str) -> Result<CookCiEvidence> {
    let pr = source.pull(pr_url)?;
    let settled = |status: &str, feedback: Vec<String>| CookCiEvidence {
        status: status.into(),
        head_sha: pr.head_sha.clone(),
        checks: Vec::new(),
        feedback,
    };
    if pr.merged {
        return Ok(settled("verified", Vec::new()));
    }
    if pr.state.eq_ignore_ascii_case("closed") {
        return Ok(settled(
            "pr_closed",
            vec![format!("{pr_url} was closed without merging")],
        ));
    }
    if pr.conflicting() {
        let base = if pr.base_ref.is_empty() {
            "the base branch"
        } else {
            pr.base_ref.as_str()
        };
        return Ok(settled(
            "ci_gate_failed",
            vec![format!(
                "{pr_url} has a merge conflict with {base}; GitHub will not run pull_request CI until the conflict is resolved"
            )],
        ));
    }
    let (head_sha, mut checks) = source.checks(pr_url)?;
    let mut failed = Vec::new();
    let mut infra = false;
    let mut pending = checks.is_empty();
    for check in &mut checks {
        let state = check["state"].as_str().unwrap_or("").to_ascii_uppercase();
        match state.as_str() {
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
            state if is_infrastructure_state(state) => infra = true,
            state if is_failure_state(state) => {
                failed.push(format!(
                    "{}: {}",
                    check["name"].as_str().unwrap_or("unknown"),
                    check["link"].as_str().unwrap_or("")
                ));
                // The log is feedback, not classification: an unreadable log
                // still leaves the check red.
                let excerpt = source
                    .log_excerpt(pr_url, check)
                    .unwrap_or_else(|error| {
                        crate::log_status!("agent-task", "CI log read failed: {}", error);
                        None
                    })
                    .or_else(|| check["summary"].as_str().and_then(failure_log_excerpt));
                if let Some(excerpt) = excerpt {
                    check["log_excerpt"] = Value::String(excerpt);
                }
            }
            _ => pending = true,
        }
    }
    let status = if !failed.is_empty() {
        "ci_gate_failed"
    } else if infra {
        "ci_infrastructure"
    } else if pending {
        "awaiting_ci"
    } else {
        "verified"
    };
    Ok(CookCiEvidence {
        status: status.into(),
        head_sha,
        checks,
        feedback: failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake(Vec<Value>);
    impl CookCiSource for Fake {
        fn pull(&self, _: &str) -> Result<CookPrState> {
            Ok(open_pr())
        }
        fn checks(&self, _: &str) -> Result<(String, Vec<Value>)> {
            Ok(("head".into(), self.0.clone()))
        }
    }
    fn open_pr() -> CookPrState {
        CookPrState {
            state: "open".into(),
            mergeable: Some(true),
            mergeable_state: "clean".into(),
            base_ref: "main".into(),
            head_sha: "head".into(),
            ..CookPrState::default()
        }
    }
    /// A PR whose state alone must settle classification; reading checks fails.
    struct PrOnly(CookPrState);
    impl CookCiSource for PrOnly {
        fn pull(&self, _: &str) -> Result<CookPrState> {
            Ok(self.0.clone())
        }
        fn checks(&self, _: &str) -> Result<(String, Vec<Value>)> {
            Err(Error::internal_unexpected("checks must not be read"))
        }
    }
    fn poll(state: &str) -> CookCiEvidence {
        poll_cook_ci(
            &Fake(vec![
                serde_json::json!({"name":"candidate", "state":state,"link":"https://ci/log"}),
            ]),
            "pr",
        )
        .unwrap()
    }
    #[test]
    fn cook_ci_check_states_map_to_evidence_status() {
        for (state, status, feedback) in [
            ("SUCCESS", "verified", vec![]),
            (
                "FAILURE",
                "ci_gate_failed",
                vec!["candidate: https://ci/log".to_string()],
            ),
            ("CANCELLED", "ci_infrastructure", vec![]),
            ("TIMED_OUT", "ci_infrastructure", vec![]),
            ("IN_PROGRESS", "awaiting_ci", vec![]),
        ] {
            let evidence = poll(state);
            assert_eq!(evidence.status, status, "{state}");
            assert_eq!(evidence.feedback, feedback, "{state}");
        }
        assert_eq!(
            poll_cook_ci(&Fake(vec![]), "pr").unwrap().status,
            "awaiting_ci"
        );
    }
    #[test]
    fn cook_ci_conflicting_pr_fails_and_names_base() {
        for (mergeable, state) in [(Some(false), "dirty"), (None, "dirty")] {
            let evidence = poll_cook_ci(
                &PrOnly(CookPrState {
                    mergeable,
                    mergeable_state: state.into(),
                    ..open_pr()
                }),
                "https://github.com/o/r/pull/1",
            )
            .unwrap();
            assert_eq!(evidence.status, "ci_gate_failed");
            assert_eq!(evidence.feedback.len(), 1);
            assert!(evidence.feedback[0].contains("merge conflict with main"));
            assert!(evidence.feedback[0].contains("will not run pull_request CI"));
        }
    }
    #[test]
    fn cook_ci_merged_pr_is_verified() {
        let evidence = poll_cook_ci(
            &PrOnly(CookPrState {
                state: "closed".into(),
                merged: true,
                mergeable: None,
                ..open_pr()
            }),
            "pr",
        )
        .unwrap();
        assert_eq!(evidence.status, "verified");
        assert_eq!(evidence.head_sha, "head");
        assert!(evidence.feedback.is_empty());
    }
    #[test]
    fn cook_ci_closed_unmerged_pr_is_terminal() {
        let evidence = poll_cook_ci(
            &PrOnly(CookPrState {
                state: "closed".into(),
                ..open_pr()
            }),
            "pr",
        )
        .unwrap();
        assert_eq!(evidence.status, "pr_closed");
        assert_eq!(evidence.feedback, ["pr was closed without merging"]);
    }
    #[test]
    fn cook_ci_unknown_mergeability_still_reads_checks() {
        let source = Fake(vec![
            serde_json::json!({"name":"candidate","state":"SUCCESS"}),
        ]);
        struct Computing(Fake);
        impl CookCiSource for Computing {
            fn pull(&self, _: &str) -> Result<CookPrState> {
                Ok(CookPrState {
                    mergeable: None,
                    mergeable_state: "unknown".into(),
                    ..open_pr()
                })
            }
            fn checks(&self, url: &str) -> Result<(String, Vec<Value>)> {
                self.0.checks(url)
            }
        }
        assert_eq!(
            poll_cook_ci(&Computing(source), "pr").unwrap().status,
            "verified"
        );
    }
    #[test]
    fn cook_ci_failing_check_carries_a_bounded_log_excerpt() {
        struct Logged;
        impl CookCiSource for Logged {
            fn pull(&self, _: &str) -> Result<CookPrState> {
                Ok(open_pr())
            }
            fn checks(&self, _: &str) -> Result<(String, Vec<Value>)> {
                Ok((
                    "head".into(),
                    vec![
                        serde_json::json!({"name":"test","state":"FAILURE","link":"https://ci/1"}),
                        serde_json::json!({"name":"lint","state":"FAILURE","summary":"2 lint errors"}),
                    ],
                ))
            }
            fn log_excerpt(&self, _: &str, check: &Value) -> Result<Option<String>> {
                Ok((check["name"] == "test")
                    .then(|| failure_log_excerpt("2026-01-01T00:00:00.0000000Z assertion failed"))
                    .flatten())
            }
        }
        let evidence = poll_cook_ci(&Logged, "pr").unwrap();
        assert_eq!(evidence.status, "ci_gate_failed");
        assert_eq!(evidence.checks[0]["log_excerpt"], "assertion failed");
        assert_eq!(evidence.checks[1]["log_excerpt"], "2 lint errors");

        let long = (0..500).map(|n| format!("line {n}")).collect::<Vec<_>>();
        let tail = failure_log_excerpt(&long.join("\n")).unwrap();
        assert_eq!(tail.lines().count(), LOG_EXCERPT_MAX_LINES);
        assert!(tail.ends_with("line 499"));
        assert!(failure_log_excerpt("\n  \n").is_none());
    }
    /// Homeboy's own CI (run 46483088810): the failure sits thousands of lines
    /// above `post-pr-comment.sh` env and git cleanup noise.
    #[test]
    fn cook_ci_failure_excerpt_shows_the_failing_test_not_the_cleanup_tail() {
        let log = include_str!("fixtures/cook-ci-failed-job.log");
        let excerpt = failure_log_excerpt(log).unwrap();
        let test = "cook_feedback_and_pre_execution_failure_recovery_queue_a_retry";
        assert!(excerpt.contains(&format!("FAIL [   8.070s] ( 1699/11067) homeboy-agents agent_task_service::cook::tests::{test}")), "{excerpt}");
        assert!(
            excerpt.contains(&format!("{test}' (134206) has overflowed its stack")),
            "{excerpt}"
        );
        assert!(excerpt.contains(
            "panicked at crates/homeboy-agents/src/agent_task_service/cook_tests.rs:6376:17:"
        ));
        assert!(excerpt.contains("recovery test child failed: signal: 6 (SIGABRT)"));
        assert!(excerpt.contains("test result: FAILED. 11066 passed; 1 failed; 32 ignored"));
        assert!(!excerpt.contains("git config --local"), "{excerpt}");
        assert!(!excerpt.contains("Cleaning up orphan processes"));
        assert!(!excerpt.contains("HOMEBOY_FAILURE_DIGEST_FILE"));
        // Workflow script source that echoes an annotation is not one.
        assert!(!excerpt.contains("echo "), "{excerpt}");
        assert!(excerpt.contains("##[error]Process completed with exit code 1."));
        assert!(!excerpt.contains('\u{1b}'));
        assert!(excerpt.lines().count() <= LOG_EXCERPT_MAX_LINES);
        assert!(excerpt.len() <= LOG_EXCERPT_MAX_BYTES);
        let lines = excerpt
            .lines()
            .filter(|line| *line != "...")
            .collect::<Vec<_>>();
        let unique = lines
            .iter()
            .map(|line| line.trim())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), lines.len(), "repeated lines are kept once");
    }

    /// Annotations ahead of the failure on a multi-failure log yield the
    /// budget to failed tests and panics.
    #[test]
    fn cook_ci_failure_excerpt_fills_the_budget_by_priority() {
        let mut log = (0..80)
            .map(|n| format!("##[error]step {n} reported a problem"))
            .collect::<Vec<_>>();
        for test in ["alpha", "beta"] {
            log.push(format!("        FAIL [   1.000s] crate tests::{test}"));
            log.push(format!(
                "    thread 'tests::{test}' panicked at src/lib.rs:1:1:"
            ));
            log.push(format!("    {test} went wrong"));
        }
        log.push("error[E0308]: mismatched types".into());
        let excerpt = failure_log_excerpt(&log.join("\n")).unwrap();
        for test in ["alpha", "beta"] {
            assert!(
                excerpt.contains(&format!("crate tests::{test}")),
                "{excerpt}"
            );
            assert!(excerpt.contains(&format!("{test} went wrong")), "{excerpt}");
        }
        assert!(excerpt.contains("error[E0308]: mismatched types"));
        assert!(excerpt.contains("##[error]step 0 reported a problem"));
        assert!(!excerpt.contains("##[error]step 60 reported a problem"));
        assert!(excerpt.lines().count() <= LOG_EXCERPT_MAX_LINES);
    }
}
