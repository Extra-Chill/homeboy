//! A speculative formatting pass during fresh Cook promotion. The original
//! checkpoint remains authoritative until a complete fresh gate round passes.

use super::*;
use crate::agent_task::AgentTaskCandidate;
use crate::agent_task_gate::{lint_scope, verdict};
use homeboy_core::extension::lint::finding_fingerprint;
use homeboy_core::finding::HomeboyFinding;
use std::collections::HashSet;

pub(super) struct FormattedCandidate {
    pub(super) candidate: AgentTaskCandidate,
    pub(super) files: Vec<String>,
    pub(super) changed_files: Vec<String>,
    pub(super) fingerprint: super::super::AgentTaskPromotionCandidate,
}

pub(super) fn fix_and_verify(
    options: &AgentTaskPromotionRequest,
    root: &Path,
    original: &AgentTaskCandidate,
    gate: &AgentTaskGateReport,
    original_workspace: &GateWorkspaceSnapshot,
    store: &homeboy_core::observation::ObservationStore,
) -> Result<Option<(FormattedCandidate, PromotionGateRun)>> {
    if !gate.candidate_code_failure() || promotion_cancellation()() {
        return Ok(None);
    }
    let Some((component, findings)) = recorded_findings(gate) else {
        return Ok(None);
    };
    let [_, _, program] = gate.command.as_slice() else {
        return Ok(None);
    };
    let Some(invocation) = lint_scope::component_lint_invocation(program, &component) else {
        return Ok(None);
    };
    let command = format!(
        "{invocation} --fix --recorded-findings {}",
        homeboy_engine_primitives::shell::quote_args(&[serde_json::to_string(&findings)?])
    );
    // Start the speculative round without writes from the original gates or
    // their setup. If it fails, resume the interrupted round where it left off.
    let snapshot = GateWorkspaceSnapshot::capture(root)?;
    let checked = (|| {
        original_workspace.restore(root)?;
        let Some((candidate, files)) = format_candidate(options, root, original, &command, store)?
        else {
            return Ok(None);
        };
        // The snapshot restores bytes through a private index. Refresh the
        // destination index's stat information before the two-tree merge.
        run_git_trimmed(root, &["update-index", "--refresh"])?;
        run_git_trimmed(
            root,
            &[
                "read-tree",
                "-u",
                "-m",
                &original.tree_sha,
                &candidate.tree_sha,
            ],
        )?;
        let fingerprint = super::super::fingerprint::applied_candidate(
            &root.display().to_string(),
            &candidate.tree_sha,
        )?;
        let changed_files = candidate_changed_files(root, &candidate)?;
        let mut rerun = options.clone();
        // A red lint recheck cannot validate the formatted tree. Leave the
        // remaining gates to the original round if the recheck fails.
        rerun.gates.execution_policy = AgentTaskGateExecutionPolicy::DeclaredOrder;
        let gates = verdict::without_reuse(|| {
            run_promotion_gates(&rerun, root, Some(&fingerprint), Some(&candidate), store)
        })?;
        if gates.status != AgentTaskPromotionStatus::Applied
            || gates
                .deterministic_gates
                .iter()
                .any(|gate| gate.status != AgentTaskGateStatus::Succeeded || gate.exit_code != 0)
            || promotion_cancellation()()
        {
            return Ok(None);
        }
        Ok::<_, Error>(Some((
            FormattedCandidate {
                candidate,
                files,
                changed_files,
                fingerprint,
            },
            gates,
        )))
    })();
    if let Ok(Some(formatted)) = checked {
        return Ok(Some(formatted));
    }
    snapshot.restore(root)?;
    Ok(None)
}

fn format_candidate(
    options: &AgentTaskPromotionRequest,
    root: &Path,
    original: &AgentTaskCandidate,
    command: &str,
    store: &homeboy_core::observation::ObservationStore,
) -> Result<Option<(AgentTaskCandidate, Vec<String>)>> {
    let run_id = options
        .source_run_id
        .as_deref()
        .unwrap_or("unrecorded-promotion");
    let destination = observe_gate_destination(root, None)?;
    let Some(identity) = gate_candidate_identity(root, run_id, Some(&destination), Some(original))?
    else {
        return Ok(None);
    };
    let checkout = CandidateGateCheckout::materialize(root, run_id, &identity, store)?;
    // Lab verification may be remote: a mutating command must run locally
    // in this disposable checkout, never as a remotely attested gate.
    let mut local = options.clone();
    local.gates.gate_environment.lab_runner = None;
    local.gates.gate_environment.variables.insert(
        "HOMEBOY_GATE_DIFF_HEAD".into(),
        original.candidate_sha.clone(),
    );
    emit_promotion_progress(
        "gate",
        None,
        Some("applying Homeboy lint formatting".into()),
    );
    let fix = verdict::without_reuse(|| {
        crate::agent_task_gate::without_failure_rerun(|| {
            crate::agent_task_gate::with_caller_regating_unavailable(|| {
                run_promotion_gate(
                    &local,
                    &checkout.path,
                    0,
                    command,
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    store,
                    None,
                )
            })
        })
    })?;
    if fix.status != AgentTaskGateStatus::Succeeded
        || fix.exit_code != 0
        || promotion_cancellation()()
    {
        return Ok(None);
    }
    let tree = crate::agent_task_candidate_tree::workspace_tree(&checkout.path)?;
    if tree == original.tree_sha {
        return Ok(None);
    }
    let files: Vec<_> = run_git_trimmed(root, &["diff", "--name-only", &original.tree_sha, &tree])?
        .lines()
        .map(str::to_owned)
        .collect();
    let message = format!("Homeboy applied formatting\n\n{}", files.join("\n"));
    let commit = run_git_trimmed(
        root,
        &[
            "-c",
            "user.name=Homeboy",
            "-c",
            "user.email=homeboy@localhost",
            "commit-tree",
            &tree,
            "-p",
            &original.candidate_sha,
            "-m",
            &message,
        ],
    )?;
    Ok(Some((
        AgentTaskCandidate {
            candidate_sha: commit,
            tree_sha: tree,
            ..original.clone()
        },
        files,
    )))
}

/// Require complete lint evidence. The bounded agent feedback digest is not
/// an eligibility signal: it can omit a non-fixable finding.
fn recorded_findings(gate: &AgentTaskGateReport) -> Option<(String, Vec<HomeboyFinding>)> {
    if gate.capture.stdout.truncated || gate.exit_code != 1 {
        return None;
    }
    // Extensions may print progress before the CLI's JSON envelope. Parse
    // whole command-result objects only, never individual finding fragments.
    use std::ops::ControlFlow::{Break, Continue};

    let mut failed = None;
    crate::agent_task_gate::visit_lint_stdout_objects(&gate.stdout, |envelope| {
        if envelope["schema"] != "homeboy/command-result/v3"
            || envelope["command"] != "review"
            || envelope["operation"] != "lint"
        {
            return Continue(true);
        }
        let lint = &envelope["data"];
        match lint["passed"].as_bool() {
            Some(true) => Continue(true),
            Some(false) if failed.is_none() && lint["exit_code"] == 1 => {
                failed = Some(envelope);
                Continue(true)
            }
            _ => {
                failed = None;
                Break(())
            }
        }
    });
    let envelope = failed?;
    let lint = &envelope["data"];
    let mut findings: Vec<HomeboyFinding> =
        serde_json::from_value(lint["findings"].clone()).ok()?;
    if let Some(comparison) = lint.get("baseline_comparison") {
        let new: HashSet<_> = comparison["new_items"]
            .as_array()?
            .iter()
            .map(|item| item["fingerprint"].as_str())
            .collect::<Option<_>>()?;
        findings.retain(|finding| new.contains(finding_fingerprint(finding)));
        if findings
            .iter()
            .map(finding_fingerprint)
            .collect::<HashSet<_>>()
            != new
        {
            return None;
        }
    }
    if findings.is_empty()
        || findings.iter().any(|finding| {
            finding.fix.fixable != Some(true)
                || finding.message.trim().is_empty()
                || finding.location.file.as_deref().is_none_or(str::is_empty)
        })
    {
        return None;
    }
    Some((lint["component"].as_str()?.to_owned(), findings))
}
