//! Cached, immutable base measurements for Cook's directly declared test suites.

use crate::agent_task_gate::{
    test_delta::{TestFailures, TestRunner, NO_TESTS_MATCHED},
    AgentTaskGateReport, AgentTaskGateRevealPolicy, AgentTaskGateVisibility, VerifyGateOptions,
};
use homeboy_core::observation::{
    store::coordination::{ExpectedRevision, RecordWrite},
    ObservationStore,
};
use homeboy_core::{Error, Result};
use sha2::{Digest, Sha256};
use std::path::Path;

const RECORDS: &str = "cook-test-base-v1";
pub(crate) const PHASE: &str = "test_base_check";
pub(crate) const BASELINE_RED: &str = "baseline_red";

/// Whether the base could not be measured because storage is unavailable,
/// which says nothing about the base itself.
pub(super) fn storage_unavailable(error: &Error) -> bool {
    error.details["classification"] != BASELINE_RED
        && (error.is_storage_exhausted()
            || error.code == homeboy_core::ErrorCode::ResourceCapacityReserve
            || homeboy_core::error::message_reports_storage_exhaustion(&error.attributed_message()))
}

pub(crate) fn runner(gates: &VerifyGateOptions, command: &str) -> Option<TestRunner> {
    if gates.linked_components.is_some() || gates.repro.iter().any(|repro| repro == command) {
        return None;
    }
    TestRunner::for_command(command)
}

/// What a refused base run leaves to look at: its failing tests when the output
/// names them and the gate may reveal them, otherwise where the output is stored.
fn refusal_evidence(runner: TestRunner, report: &AgentTaskGateReport) -> String {
    const MAX_NAMES: usize = 10;
    let revealed = report.visibility != AgentTaskGateVisibility::Private
        || report.reveal_policy == AgentTaskGateRevealPolicy::FullEvidence;
    let ids = runner.parse(report).ids;
    if revealed && !ids.is_empty() {
        let names = ids
            .iter()
            .take(MAX_NAMES)
            .map(|id| homeboy_core::redaction::redact_string(id))
            .collect::<Vec<_>>()
            .join(", ");
        let more = match ids.len().saturating_sub(MAX_NAMES) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        return format!("; failing tests: {names}{more}");
    }
    let artifact = report
        .lab_receipt
        .as_ref()
        .and_then(|receipt| receipt["artifact_ref"].as_str());
    match (artifact, &report.verdict) {
        (Some(artifact), _) => format!("; gate output: {artifact}"),
        (None, Some(verdict)) => {
            let host = report
                .environment
                .lab_runner
                .as_ref()
                .map_or_else(String::new, |runner| format!(" on {runner}"));
            format!("; gate output: {}{host}", verdict.original_run)
        }
        (None, None) => String::new(),
    }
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
    let red = |reason: &str| {
        let mut error = Error::invalid_argument(
            "verify",
            format!("gate-{index} is baseline_red on {base}: {reason}"),
        );
        error.details["classification"] = serde_json::json!(BASELINE_RED);
        error
    };
    let failures = super::cook_repro::with_detached_base_checkout(repo, base, |workspace| {
        super::cook_repro::hydrate_base_workspace(
            workspace,
            &environment,
            &[command.to_owned()],
            gates.gate_timeout(),
        )
        .map_err(|error| {
            if storage_unavailable(&error) {
                error
            } else {
                red("dependency setup failed")
            }
        })?;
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
            // Before parsing: failures caused by a full disk are not the
            // base's own, and must not be cached as pre-existing.
            if report.storage_unavailable() {
                return Err(Error::storage_exhausted(
                    "the test command ran out of storage",
                    None,
                ));
            }
            let refuse =
                |reason: &str| red(&format!("{reason}{}", refusal_evidence(runner, &report)));
            let failures = runner.failures(&report).map_err(|reason| {
                if reason == NO_TESTS_MATCHED && visibility == AgentTaskGateVisibility::Visible {
                    let command = homeboy_core::redaction::redact_string(command);
                    red(&format!("{reason}: `{command}`"))
                } else {
                    refuse(reason)
                }
            })?;
            if !failures.ids.is_empty() && failures.passed == 0 {
                return Err(refuse("whole test suite is red"));
            }
            Ok(failures)
        })();
        run_dir.finish(observed.is_ok());
        observed
    })
    .map_err(|error| {
        if !storage_unavailable(&error)
            || error.code == homeboy_core::ErrorCode::ResourceCapacityReserve
        {
            return error;
        }
        Error::storage_exhausted(
            format!(
                "gate-{index} could not be measured on {base}: {}",
                error.attributed_message()
            ),
            Some("measure the Cook test base".into()),
        )
        // The measurement can run again once capacity is reclaimed.
        .with_retryable(true)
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
            measure(
                store,
                repo,
                &base,
                gates,
                (i + offset + 1, command, runner),
                (visibility, reveal),
            )?;
        }
        Ok(())
    })
}

pub(super) fn has_gates(gates: &VerifyGateOptions) -> bool {
    gates
        .verify
        .iter()
        .chain(&gates.private_verify)
        .any(|command| runner(gates, command).is_some())
}
