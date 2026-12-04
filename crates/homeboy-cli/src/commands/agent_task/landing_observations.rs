//! Read CI-exported test observations, not GitHub's wrapper annotations.
use super::{gh, gh_json};
use homeboy::core::{Error, Result};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};

pub(super) fn base_check_passed(base: &Value, name: &str) -> bool {
    let runs = base["check_runs"].as_array();
    // Refuse truncated or ambiguous baselines. Skipped is not a passing baseline.
    runs.is_some_and(|runs| {
        base["total_count"].as_u64() == Some(runs.len() as u64)
            && runs.iter().filter(|r| r["name"] == name).count() == 1
            && runs
                .iter()
                .any(|r| r["name"] == name && r["conclusion"] == "success")
    })
}

fn evidence_error(message: impl Into<String>) -> Error {
    Error::internal_unexpected(message)
}

pub(super) fn observation_failures(
    repo: &str,
    workflow: &str,
    sha: &str,
    check: &str,
    changed: &BTreeSet<&str>,
) -> Result<Vec<String>> {
    // Do not explain lint/build failures with a different job's test results.
    if !check
        .split('/')
        .next_back()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .starts_with("test")
        && !check
            .split('/')
            .next_back()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .starts_with("candidate test")
    {
        return Err(evidence_error("failed check is not a test check"));
    }
    let workflow_info = gh_json(&["api", &format!("repos/{repo}/actions/runs/{workflow}")])?;
    if workflow_info["head_sha"] != sha {
        return Err(evidence_error("workflow does not match candidate SHA"));
    }
    let dir = tempfile::tempdir().map_err(|e| evidence_error(e.to_string()))?;
    gh(&[
        "run",
        "download",
        workflow,
        "--repo",
        repo,
        "--pattern",
        "homeboy-observations-*-review-test-*",
        "--dir",
        dir.path()
            .to_str()
            .ok_or_else(|| evidence_error("invalid observation directory"))?,
    ])?;
    let mut tests = BTreeSet::new();
    for entry in std::fs::read_dir(dir.path()).map_err(|e| evidence_error(e.to_string()))? {
        let path = entry.map_err(|e| evidence_error(e.to_string()))?.path();
        if !path.is_dir() {
            continue;
        }
        tests.extend(bundle_failures(
            &load(&path.join("runs.json"))?,
            &load(&path.join("test_failures.json"))?,
            sha,
            changed,
        )?);
    }
    if tests.is_empty() {
        return Err(evidence_error("no failing test observations"));
    }
    Ok(tests.into_iter().collect())
}

fn load(path: &Path) -> Result<Value> {
    let bytes = std::fs::read(path).map_err(|e| evidence_error(e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| evidence_error(e.to_string()))
}

fn bundle_failures(
    runs: &Value,
    findings: &Value,
    sha: &str,
    changed: &BTreeSet<&str>,
) -> Result<Vec<String>> {
    let runs = runs
        .as_array()
        .ok_or_else(|| evidence_error("invalid observation runs"))?;
    let findings = findings
        .as_array()
        .ok_or_else(|| evidence_error("invalid test failures"))?;
    let mut tests = Vec::new();
    for run in runs
        .iter()
        .filter(|r| r["kind"] == "test" && (r["status"] == "fail" || r["status"] == "error"))
    {
        let observed_sha = run["git_sha"].as_str().unwrap_or_default();
        // Export windows may include older commands. Never use those as evidence.
        if observed_sha.len() < 7 || !sha.starts_with(observed_sha) {
            continue;
        }
        let failures = findings
            .iter()
            .filter(|f| f["run_id"] == run["id"])
            .collect::<Vec<_>>();
        let count = run
            .pointer("/metadata_json/test_counts/failed")
            .and_then(Value::as_u64);
        if count != Some(failures.len() as u64) || failures.is_empty() {
            return Err(evidence_error(
                "test identities do not account for all failures",
            ));
        }
        for finding in failures {
            let name = finding
                .pointer("/metadata/test_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| evidence_error("missing test identity"))?;
            let file = test_file(finding).ok_or_else(|| evidence_error("missing test file"))?;
            if changed.contains(file) {
                return Err(evidence_error(format!(
                    "failing test touches PR file: {file}"
                )));
            }
            tests.push(format!("{file}:{name}"));
        }
    }
    Ok(tests)
}

fn safe_file(file: &str) -> Option<&str> {
    let file = file.strip_prefix("./").unwrap_or(file);
    (!file.is_empty()
        && !file.starts_with('/')
        && !file.contains('\\')
        && !file.split('/').any(|s| s == ".." || s.is_empty()))
    .then_some(file)
}

fn test_file(finding: &Value) -> Option<&str> {
    if let Some(file) = finding
        .pointer("/metadata/test_file")
        .and_then(Value::as_str)
        .and_then(safe_file)
    {
        return Some(file);
    }
    // Rust sidecars currently leave test_file empty but retain the panic site.
    // Only accept an explicit Rust panic location, never an arbitrary log path.
    for field in ["stdout_excerpt", "stderr_excerpt"] {
        if let Some(excerpt) = finding["raw"][field].as_str() {
            for line in excerpt
                .lines()
                .filter(|line| line.starts_with("thread '") && line.contains(" panicked at "))
            {
                let (_, location) = line.split_once(" panicked at ")?;
                let location = location.trim_end_matches(':');
                let (location, column) = location.rsplit_once(':')?;
                let (file, row) = location.rsplit_once(':')?;
                if row.parse::<u64>().is_ok() && column.parse::<u64>().is_ok() {
                    return safe_file(file);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn runs() -> Value {
        json!([{"id":"r", "kind":"test", "status":"fail", "git_sha":"1234567",
            "metadata_json":{"test_counts":{"failed":1}}}])
    }
    fn findings() -> Value {
        json!([{"run_id":"r", "metadata":{"test_name":"suite::flake", "test_file":""},
            "raw":{"stdout_excerpt":"\nthread 'suite::flake' (1) panicked at crates/demo/src/lib.rs:42:9:\nassertion failed"}}])
    }
    #[test]
    fn real_ci_shape_uses_panic_site_not_wrapper_annotation() {
        let result = bundle_failures(&runs(), &findings(), "123456789", &BTreeSet::new()).unwrap();
        assert_eq!(result, vec!["crates/demo/src/lib.rs:suite::flake"]);
        assert!(bundle_failures(
            &runs(),
            &findings(),
            "123456789",
            &BTreeSet::from(["crates/demo/src/lib.rs"])
        )
        .is_err());
    }
    #[test]
    fn unknown_partial_and_stale_evidence_never_proves_flake() {
        let mut findings = findings();
        findings[0]["raw"] = json!({});
        assert!(bundle_failures(&runs(), &findings, "123456789", &BTreeSet::new()).is_err());
        assert!(bundle_failures(&runs(), &json!([]), "123456789", &BTreeSet::new()).is_err());
        assert!(
            bundle_failures(&runs(), &findings, "abcdefghi", &BTreeSet::new())
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn exported_ci_regression_fixture() {
        let fixture: Value =
            serde_json::from_str(include_str!("fixtures/landing-ci-46074521986.json")).unwrap();
        let sha = "2360391f889230433e92b36c63d54368e332ff08";
        let result = bundle_failures(
            &fixture["runs"],
            &fixture["test_failures"],
            sha,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(result.len(), 1);
        assert!(
            result[0].starts_with("crates/homeboy-agents/src/agent_task_gate/verdict/tests.rs:")
        );
        assert!(bundle_failures(
            &fixture["runs"],
            &fixture["test_failures"],
            sha,
            &BTreeSet::from(["crates/homeboy-agents/src/agent_task_gate/verdict/tests.rs"])
        )
        .is_err());
    }
    #[test]
    fn base_requires_unambiguous_success() {
        let mut base =
            json!({"total_count":1,"check_runs":[{"name":"Test","conclusion":"success"}]});
        assert!(base_check_passed(&base, "Test"));
        base["check_runs"][0]["conclusion"] = json!("skipped");
        assert!(!base_check_passed(&base, "Test"));
        base["total_count"] = json!(101);
        assert!(!base_check_passed(&base, "Test"));
    }
}
