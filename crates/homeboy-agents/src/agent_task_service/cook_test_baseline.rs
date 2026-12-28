//! Cached, immutable base measurements for Cook's directly declared test suites.

use crate::agent_task_gate::{
    failure_excerpt::short_output_tail,
    test_delta::{TestFailures, TestRunRefusal, TestRunner},
    AgentTaskGateReport, AgentTaskGateRevealPolicy, AgentTaskGateVisibility, VerifyGateOptions,
};
use homeboy_core::observation::{
    store::coordination::{ExpectedRevision, RecordWrite},
    ObservationStore,
};
use homeboy_core::{cook_status::CookStatus, Error, Result};
use sha2::{Digest, Sha256};
use std::path::Path;

const RECORDS: &str = "cook-test-base-v1";
pub(crate) const PHASE: &str = "test_base_check";
const BASELINE_RED: &str = "baseline_red";
const ENVIRONMENT: &str = "environment";

pub(super) fn stop_status(details: &serde_json::Value) -> Option<CookStatus> {
    match details["classification"].as_str()? {
        BASELINE_RED => Some(CookStatus::BaselineRed),
        ENVIRONMENT if details["pre_execution_phase"] == PHASE => {
            Some(CookStatus::BlockedEnvironment)
        }
        _ => None,
    }
}

fn unmeasured(index: usize, base: &str, cause: &str, mut error: Error) -> Error {
    let message = error.attributed_message();
    error.message = homeboy_core::redaction::redact_string(&format!(
        "gate-{index} could not be measured on {base}: {cause}: {message}"
    ));
    if !error.details.is_object() {
        error.details = serde_json::json!({});
    }
    error.details["classification"] = serde_json::json!(ENVIRONMENT);
    error.details["pre_execution_phase"] = serde_json::json!(PHASE);
    error.with_retryable(true)
}

pub(crate) fn runner(gates: &VerifyGateOptions, command: &str) -> Option<TestRunner> {
    if gates.linked_components.is_some() || gates.repro.iter().any(|repro| repro == command) {
        return None;
    }
    TestRunner::for_command(command)
}

/// The visible evidence is shared by the error and its durable diagnostic.
fn refusal_evidence(
    report: &AgentTaskGateReport,
    ids: &std::collections::BTreeSet<String>,
    revealed: bool,
) -> String {
    use std::fmt::Write;

    const MAX_NAMES: usize = 10;
    let mut evidence = String::new();
    let receipt = report.lab_receipt.as_ref();
    if revealed {
        let _ = write!(evidence, "; exit code: {}", report.exit_code);
        if let Some(job) = receipt.and_then(|receipt| {
            receipt["job_id"].as_str().or_else(|| {
                receipt
                    .pointer("/execution_context/context/runner_job_id")?
                    .as_str()
            })
        }) {
            let _ = write!(evidence, "; runner job: {job}");
        }
    }
    if let Some(artifact) = receipt.and_then(|receipt| receipt["artifact_ref"].as_str()) {
        let _ = write!(evidence, "; gate output: {artifact}");
    } else if let Some(verdict) = &report.verdict {
        let _ = write!(evidence, "; gate output: {}", verdict.original_run);
        if let Some(runner) = &report.environment.lab_runner {
            let _ = write!(evidence, " on {runner}");
        }
    }
    if revealed {
        if ids.is_empty() {
            let tail = short_output_tail(&report.stdout, &report.stderr);
            if !tail.is_empty() {
                let _ = write!(evidence, "; output tail:\n{tail}");
            }
        } else {
            let names = ids
                .iter()
                .take(MAX_NAMES)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(evidence, "; failing tests: {names}");
            if ids.len() > MAX_NAMES {
                let _ = write!(evidence, " and {} more", ids.len() - MAX_NAMES);
            }
        }
    }
    homeboy_core::redaction::redact_string(&evidence)
}

fn checked_failures(
    index: usize,
    base: &str,
    runner: TestRunner,
    report: &AgentTaskGateReport,
) -> Result<TestFailures> {
    let revealed = report.visibility != AgentTaskGateVisibility::Private
        || report.reveal_policy == AgentTaskGateRevealPolicy::FullEvidence;
    let storage = report.storage_unavailable();
    let (red, reason, failures) = match runner.failures(report) {
        result if storage => (
            false,
            "the test command ran out of storage".to_owned(),
            result.unwrap_or_else(|_| runner.parse(report)),
        ),
        Ok(failures) if !failures.ids.is_empty() && failures.passed == 0 => {
            (true, "whole test suite is red".to_owned(), failures)
        }
        Ok(failures) => return Ok(failures),
        Err(TestRunRefusal::NoTestsMatched) => return Ok(TestFailures::default()),
        Err(refusal) => {
            let failures = runner.parse(report);
            let red = refusal.shows_broken_base(&failures);
            let reason = if revealed {
                refusal.to_string()
            } else {
                "the private test gate did not establish a comparable result".to_owned()
            };
            (red, reason, failures)
        }
    };
    let evidence = refusal_evidence(report, &failures.ids, revealed);
    if red {
        let mut error = Error::invalid_argument(
            "verify",
            format!("gate-{index} is baseline_red on {base}: {reason}{evidence}"),
        );
        error.details["classification"] = serde_json::json!(BASELINE_RED);
        return Err(error);
    }
    let diagnostic = revealed
        .then(|| {
            report
                .lab_receipt
                .as_ref()
                .and_then(|receipt| receipt["diagnostic"]["message"].as_str())
                .or_else(|| {
                    report
                        .failure_evidence
                        .as_ref()
                        .map(|evidence| evidence.summary.as_str())
                })
        })
        .flatten();
    let error = if storage {
        Error::storage_exhausted(format!("{reason}{evidence}"), None)
    } else {
        let diagnostic = diagnostic.map_or_else(String::new, |text| format!("; {text}"));
        let message =
            homeboy_core::redaction::redact_string(&format!("{reason}{diagnostic}{evidence}"));
        Error::new(
            homeboy_core::ErrorCode::InternalIoError,
            message,
            serde_json::json!({}),
        )
    };
    Err(unmeasured(index, base, "test gate unavailable", error))
}

pub(crate) fn measure(
    store: &ObservationStore,
    repo: &Path,
    base: &str,
    gates: &VerifyGateOptions,
    (index, command, runner): (usize, &str, TestRunner),
    (visibility, reveal): (AgentTaskGateVisibility, AgentTaskGateRevealPolicy),
) -> Result<TestFailures> {
    let mut environment = gates.gate_environment.clone();
    environment.hydrate_dependencies &= gates.hydrate_dependencies;
    environment.hydrate_rust_cache &= gates.hydrate_dependencies;
    // Priority and budget provenance are scheduling metadata, not test inputs.
    environment.lab_priority = None;
    environment.timeout_source = None;
    environment.auto_offload = false;
    // This checkout is already pinned; do not rewrite the shared origin ref.
    environment.base_ref = None;
    // Promotion scopes changed-since gates to the candidate; a base sample
    // scopes to the base itself, so admission and promotion share one record.
    environment
        .variables
        .insert("HOMEBOY_GATE_DIFF_HEAD".into(), base.to_string());
    if environment.lab_runner.is_none() {
        environment.lab_runner = crate::agent_task_gate::placement::declared_runner(command)?;
    }
    if let Some(placement) = crate::agent_task_promotion::active_gate_supervision()
        .and_then(|policy| (policy.placement_override)())
    {
        use homeboy_control_plane_contract::ControlPlaneGatePlacement::*;
        environment.lab_runner = match placement {
            Local => None,
            Lab { runner_id } => Some(runner_id),
        };
        environment.auto_offload = false;
    }
    let common_dir = homeboy_core::git::git_common_dir(repo, None)?;
    let identity = serde_json::to_vec(&serde_json::json!([
        common_dir,
        base,
        command,
        visibility,
        reveal,
        environment,
        gates.gate_package_artifacts,
        gates.gate_toolchains,
        gates.gate_timeout_seconds,
        gates.gate_no_progress_timeout_seconds,
        std::env::consts::OS,
        std::env::consts::ARCH
    ]))
    .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let key = format!("{:x}", Sha256::digest(identity));
    if let Some(record) = store.coordination_record(RECORDS, &key)? {
        return serde_json::from_value(record.payload)
            .map_err(|error| Error::internal_json(error.to_string(), None));
    }
    let failures = super::cook_repro::with_detached_base_checkout(repo, base, |workspace| {
        super::cook_repro::hydrate_base_workspace(
            workspace,
            &environment,
            &[command.to_owned()],
            gates.gate_timeout(),
        )
        .map_err(|error| unmeasured(index, base, "dependency setup failed", error))?;
        let run_dir = homeboy_core::engine::run_dir::RunDir::create()?;
        let observed = (|| {
            let runtime = homeboy_core::engine::invocation::InvocationGuard::acquire(
                &run_dir,
                &homeboy_core::engine::invocation::InvocationRequirements::default(),
            )?;
            let report = crate::agent_task_gate::run_gate_command_with_timeout(
                workspace,
                index,
                command,
                visibility,
                reveal,
                &runtime.context().tmp_dir,
                gates.gate_timeout(),
                &environment,
                &gates.gate_package_artifacts,
            )?;
            checked_failures(index, base, runner, &report)
        })();
        run_dir.finish(observed.is_ok());
        observed
    })
    .map_err(|error| {
        if stop_status(&error.details).is_some() {
            error
        } else {
            unmeasured(index, base, "base execution failed", error)
        }
    })?;
    let payload = serde_json::to_value(&failures)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    store.put_coordination_record(
        RECORDS,
        &key,
        ExpectedRevision::Absent,
        RecordWrite {
            state: "measured",
            payload: &payload,
            expires_at_ms: None,
        },
    )?;
    Ok(failures)
}

pub(super) fn admit(store: &ObservationStore, options: &super::cook::CookRequest) -> Result<()> {
    let (Some(base), Some(repo)) = (
        super::cook_workspace::pinned_cook_base_sha(options),
        options.workspace.source_worktree_path.as_deref(),
    ) else {
        return Ok(());
    };
    let gates = &options.gates;
    let offset = usize::from(gates.test_execution_plan.is_some());
    let commands = gates
        .verify
        .iter()
        .map(|command| {
            (
                command,
                AgentTaskGateVisibility::Visible,
                AgentTaskGateRevealPolicy::FullEvidence,
            )
        })
        .chain(gates.private_verify.iter().map(|command| {
            (
                command,
                AgentTaskGateVisibility::Private,
                gates.private_gate_reveal,
            )
        }));
    crate::agent_task_promotion::with_gate_supervision(gates.declared_supervision(), || {
        for (i, (command, visibility, reveal)) in commands.enumerate() {
            let Some(runner) = runner(gates, command) else {
                continue;
            };
            let index = i + offset + 1;
            let measurement = measure(
                store,
                repo,
                &base,
                gates,
                (index, command, runner),
                (visibility, reveal),
            )?;
            if measurement.no_tests_matched() {
                let name = if visibility == AgentTaskGateVisibility::Visible {
                    crate::agent_task_gate::gate_label(command, &gates.input_sources).map(|label| {
                        let label = homeboy_core::redaction::redact_string(&label);
                        format!("gate-{index} ({})", label.replace(['\r', '\n'], " "))
                    })
                } else {
                    None
                }
                .unwrap_or_else(|| format!("gate-{index}"));
                eprintln!("Cook gate admission: {name} matched no tests on the base; the candidate must add and pass them.");
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_base_check_does_not_reveal_its_output() {
        for stdout in [
            "test private_test_name ... FAILED\nprivate_output",
            "test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\nprivate_output",
        ] {
            let mut report = AgentTaskGateReport::new(
                "gate-1",
                vec!["private_command".into()],
                101,
                stdout,
                "private_stderr",
                None,
                AgentTaskGateVisibility::Private,
                AgentTaskGateRevealPolicy::NoDetail,
                Default::default(),
            );
            report.lab_receipt = Some(serde_json::json!({
                "artifact_ref": "homeboy://run/test/artifact/output",
                "job_id": "private_job",
                "diagnostic": {"message": "private_diagnostic"}
            }));
            let error = checked_failures(1, "base", TestRunner::Cargo, &report)
                .unwrap_err();
            assert_eq!(stop_status(&error.details), Some(CookStatus::BaselineRed));
            let serialized = format!("{} {}", error.message, error.details);
            assert!(serialized.contains("homeboy://run/test/artifact/output"));
            for hidden in ["private_test_name", "private_output", "private_stderr", "private_command", "private_job", "private_diagnostic", "101", "counted 3"] {
                assert!(!serialized.contains(hidden), "{serialized}");
            }
        }
    }
}

pub(super) fn has_gates(gates: &VerifyGateOptions) -> bool {
    gates
        .verify
        .iter()
        .chain(&gates.private_verify)
        .any(|command| runner(gates, command).is_some())
}
