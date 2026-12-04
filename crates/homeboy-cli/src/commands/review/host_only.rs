//! Compare exact test failures without treating a skipped or unmeasured run as green.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use homeboy::core::{git, lab_routing, parsed_command_preflight, resource_policy_context};
use homeboy_extension_contract::{test_results::TestRuntimeEvidence, ExtensionCapability};
use serde_json::{json, Value};

use crate::commands::test::TestArgs;

pub(super) fn with_placement((mut value, code): (Value, i32)) -> (Value, i32) {
    value["placement"] = if let Some(runner) = resource_policy_context::lab_execution_runner_id() {
        use homeboy::core::observation::{env_json, LAB_OFFLOAD_METADATA_ENV};
        let metadata = env_json(LAB_OFFLOAD_METADATA_ENV);
        let reason = metadata
            .as_ref()
            .and_then(|value| value["selection_reason"].as_str())
            .unwrap_or("review executed inside a Lab runner job");
        json!({"selected": "lab", "runner_id": runner, "reason": reason})
    } else {
        let preflight = parsed_command_preflight::captured_result();
        let reason = preflight
            .as_ref()
            .map_or("executed on this host", |result| {
                if result.placement.override_authorization.authorized {
                    "operator requested --placement local"
                } else if result.generic_route_runner_id.is_some() {
                    "Lab dispatch fell back before execution"
                } else if let Some(reason) = result.placement.fallback.reason.as_deref() {
                    reason
                } else if result.placement.runner.is_some() {
                    "review scope did not authorize automatic Lab dispatch"
                } else {
                    "no ready Lab runner was selected"
                }
            });
        json!({"selected": "local", "reason": reason})
    };
    (value, code)
}

pub(super) struct Comparison {
    path: String,
    component: String,
    commit: String,
}

impl Comparison {
    pub(super) fn prepare(
        args: &TestArgs,
        component: &homeboy::core::component::Component,
    ) -> Option<Self> {
        if lab_routing::is_lab_offload_subprocess()
            || resource_policy_context::has_lab_execution_provenance()
            || resource_policy_context::is_ci_execution()
            || args.review_exact_test_ids.is_some()
            || args.release_readiness_source.is_some()
            || args.coverage
            || args.coverage_min.is_some()
            || args.differential
            || args.analyze
            || args.preflight_only
            || args.restore_checkout
            || args.baseline_args.baseline
            || args.baseline_args.ratchet
            || args.ci_job.is_some()
            || args.changed.is_scoped()
            || !args.args.is_empty()
            || args.setting_args.has_overrides()
            || !args.extension_override.extensions.is_empty()
            || component.has_script(ExtensionCapability::Test)
        {
            return None;
        }
        let path = Path::new(&component.local_path);
        let commit = clean_commit(path)?;
        Some(Self {
            path: component.local_path.clone(),
            component: component.id.clone(),
            commit,
        })
    }

    pub(super) fn diagnose(self, value: &mut Value, code: &mut i32) {
        // A timed-out or otherwise incomplete suite may still contain some
        // failed test IDs. Passing those on Lab cannot clear the gate.
        if value.pointer("/failure/category").and_then(Value::as_str) != Some("findings") {
            return;
        }
        let Some(ids) = failed_ids(value) else { return };
        let path = Path::new(&self.path);
        if clean_commit(path).as_deref() != Some(self.commit.as_str()) {
            return;
        }
        let Some(runner) = comparison_runner() else {
            return;
        };
        let Some(comparison) = self.run(&runner, &ids) else {
            return;
        };
        if comparison["comparison_commit"] != self.commit
            || comparison["placement"]["runner_id"] != runner
            || comparison["placement"]["selected"] != "lab"
        {
            return;
        }
        let passed = confirmed_passes(&comparison, &ids);
        if !passed.is_empty() {
            apply_diagnosis(
                value,
                code,
                &ids,
                &passed,
                &runner,
                environment(&self.path),
                &comparison["comparison_environment"],
            );
        }
    }

    fn run(&self, runner: &str, ids: &BTreeSet<String>) -> Option<Value> {
        use homeboy::core::error::posix_quote_arg;
        use homeboy::core::server::client::execute_local_command_in_dir_with_timeout;
        let executable = std::env::current_exe().ok()?;
        let selection = serde_json::to_string(ids).ok()?;
        // Keep the payload below per-argument and transport size limits.
        if selection.len() > 16 * 1024 {
            return None;
        }
        let output_file = tempfile::NamedTempFile::new().ok()?;
        let mut args = vec![
            executable.to_str()?,
            "--placement",
            "lab",
            "--runner",
            runner,
            "--wait",
            "--output",
            output_file.path().to_str()?,
            "review",
            "test",
            &self.component,
            "--path",
            &self.path,
            "--skip-lint",
            "--ignore-baseline",
            "--review-exact-test-ids",
            &selection,
        ];
        if crate::commands::skip_deps_hydration() {
            args.insert(1, "--skip-deps-hydration");
        }
        let command = args
            .into_iter()
            .map(posix_quote_arg)
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!(
            "Comparing {} failed test(s) on Lab runner `{runner}`.",
            ids.len()
        );
        let output = execute_local_command_in_dir_with_timeout(
            &command,
            Some(&self.path),
            None,
            Duration::from_secs(30 * 60),
        );
        if output.timed_out || !matches!(output.exit_code, 0 | 1) {
            return None;
        }
        let envelope: Value =
            serde_json::from_reader(std::fs::File::open(output_file.path()).ok()?).ok()?;
        envelope.get("data").cloned()
    }
}

fn clean_commit(path: &Path) -> Option<String> {
    let commit = git::head_sha(path)?;
    git::status_porcelain(path)?.is_empty().then_some(commit)
}

fn comparison_runner() -> Option<String> {
    let ready = crate::runner::refresh_lab_runner_readiness_for_admission().ok()?;
    let id = ready.selected_runner_id.as_ref()?;
    (crate::commands::utils::resource_policy::lab_readiness_admits_runner(id, Some(&ready))
        && !crate::runner::runners::is_host_daemon_runner(id))
    .then(|| id.clone())
}

fn runtime(value: &Value) -> Option<TestRuntimeEvidence> {
    serde_json::from_value(value.get("test_runtime_evidence")?.clone()).ok()
}

fn failed_ids(value: &Value) -> Option<BTreeSet<String>> {
    let TestRuntimeEvidence::Complete {
        runner,
        failed_test_ids,
        failed_test_units,
        ..
    } = runtime(value)?
    else {
        return None;
    };
    let ids: BTreeSet<_> = failed_test_ids.into_iter().collect();
    (matches!(runner.as_str(), "cargo" | "nextest")
        && failed_test_units.is_empty()
        && !ids.is_empty()
        && value["test_counts"]["failed"].as_u64() == Some(ids.len() as u64))
    .then_some(ids)
}

fn confirmed_passes(comparison: &Value, ids: &BTreeSet<String>) -> BTreeSet<String> {
    let Some(TestRuntimeEvidence::Complete {
        tests,
        failed_test_ids,
        failed_test_units,
        ..
    }) = runtime(comparison)
    else {
        return BTreeSet::new();
    };
    let selected: BTreeSet<_> = tests.into_iter().map(|test| test.id).collect();
    let failed: BTreeSet<_> = failed_test_ids.into_iter().collect();
    let counts = &comparison["test_counts"];
    // The exact adapter reconciles the selection at execution. With skips or
    // partial counts, absence from the failure list is not a positive pass.
    if &selected != ids
        || !failed_test_units.is_empty()
        || counts["total"].as_u64() != Some(ids.len() as u64)
        || !failed.is_subset(ids)
        || counts["skipped"].as_u64() != Some(0)
        || counts["failed"].as_u64() != Some(failed.len() as u64)
        || counts["passed"].as_u64() != Some((ids.len() - failed.len()) as u64)
    {
        return BTreeSet::new();
    }
    ids.difference(&failed).cloned().collect()
}

fn apply_diagnosis(
    value: &mut Value,
    code: &mut i32,
    ids: &BTreeSet<String>,
    passed: &BTreeSet<String>,
    runner: &str,
    local: Value,
    lab: &Value,
) {
    let differences: BTreeMap<_, _> = local
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, local)| {
            let remote = lab.get(key)?;
            (!local.is_null() && !remote.is_null() && local != remote)
                .then(|| (key, json!({"local": local, "lab": remote})))
        })
        .collect();
    value["environment_diagnosis"] = json!({
        "comparison": "lab", "runner_id": runner, "differences": differences,
        "message": "These tests failed locally and passed on Lab. Observed environment differences are not proof of cause."
    });
    value["host_only"] = json!(passed);
    let candidate_failures: Vec<_> = ids.difference(passed).collect();
    value["candidate_failed_tests"] = json!(candidate_failures);
    let object = value.as_object_mut().expect("structured review result");
    for (key, local_key) in [
        ("phase", "local_phase"),
        ("failure", "local_failure"),
        ("summary", "local_summary"),
    ] {
        if let Some(local) = object.remove(key) {
            object.insert(local_key.to_string(), local);
        }
    }
    if let Some(findings) = value["findings"].as_array_mut() {
        let mut host_findings = Vec::new();
        findings.retain_mut(|finding| {
            if finding
                .pointer("/metadata/test_name")
                .and_then(Value::as_str)
                .is_some_and(|id| passed.contains(id))
            {
                finding["metadata"]["classification"] = json!("host_only");
                host_findings.push(finding.take());
                false
            } else {
                true
            }
        });
        value["host_only_findings"] = json!(host_findings);
    }
    if candidate_failures.is_empty() {
        value["status"] = json!("host_only");
        value["passed"] = json!(true);
        value["exit_code"] = json!(0);
        *code = 0;
    } else {
        value["failure"] = json!({"phase": "test", "category": "findings", "summary":
            format!("{} test failure(s) reproduced on Lab", candidate_failures.len())});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(selected: &[&str], failed: &[&str], skipped: usize) -> Value {
        json!({
            "test_runtime_evidence": {
                "status": "complete", "runner": "nextest", "runner_fingerprint": "runner",
                "workspace_fingerprint": "workspace", "execution_fingerprint": "execution",
                "tests": selected.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
                "failed_test_ids": failed,
            },
            "test_counts": {"total": selected.len(), "failed": failed.len(), "skipped": skipped,
                "passed": selected.len() - failed.len() - skipped},
            "findings": failed.iter().map(|id| json!({"metadata": {"test_name": id}})).collect::<Vec<_>>(),
        })
    }

    #[test]
    fn exact_lab_pass_is_host_only_with_environment_diagnosis() {
        let mut local = result(&["host", "candidate"], &["host", "candidate"], 0);
        let ids = failed_ids(&local).unwrap();
        let lab = result(&["host", "candidate"], &["candidate"], 0);
        let passed = confirmed_passes(&lab, &ids);
        let mut code = 1;
        apply_diagnosis(
            &mut local,
            &mut code,
            &ids,
            &passed,
            "lab-a",
            json!({"rustc": "rustc 1.90"}),
            &json!({"rustc": "rustc 1.91"}),
        );
        assert_eq!(code, 1);
        assert_eq!(local["host_only"], json!(["host"]));
        assert_eq!(local["candidate_failed_tests"], json!(["candidate"]));
        assert_eq!(local["findings"][0]["metadata"]["test_name"], "candidate");
        assert_eq!(
            local["host_only_findings"][0]["metadata"]["classification"],
            "host_only"
        );
        assert_eq!(
            local["environment_diagnosis"]["differences"]["rustc"],
            json!({"local": "rustc 1.90", "lab": "rustc 1.91"})
        );
    }

    #[test]
    fn only_a_complete_exact_pass_can_clear_a_failure() {
        let mut local = result(&["host"], &["host"], 0);
        let ids = failed_ids(&local).unwrap();
        assert!(confirmed_passes(&result(&["host"], &[], 1), &ids).is_empty());
        assert!(confirmed_passes(&result(&["other"], &[], 0), &ids).is_empty());
        let passed = confirmed_passes(&result(&["host"], &[], 0), &ids);
        let mut code = 1;
        apply_diagnosis(
            &mut local,
            &mut code,
            &ids,
            &passed,
            "lab-a",
            json!({}),
            &json!({}),
        );
        assert_eq!(code, 0);
        assert_eq!(local["status"], "host_only");
        assert_eq!(local["candidate_failed_tests"], json!([]));
    }
}

pub(super) fn attach_comparison_identity(value: &mut Value, path: &str) {
    value["comparison_commit"] = json!(git::head_sha(Path::new(path)));
    value["comparison_environment"] = environment(path);
}

fn environment(path: &str) -> Value {
    use homeboy::core::server::client::execute_local_command_in_dir_with_timeout;
    let version = |command| {
        let output = execute_local_command_in_dir_with_timeout(
            command,
            Some(path),
            None,
            Duration::from_secs(3),
        );
        output
            .success
            .then(|| output.stdout.trim().chars().take(256).collect::<String>())
    };
    json!({"os": std::env::consts::OS, "arch": std::env::consts::ARCH,
        "rustc": version("rustc --version"), "cargo": version("cargo --version"),
        "nextest": version("cargo nextest --version")})
}
