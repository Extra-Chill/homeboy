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
    pub(super) gates: PromotionGateRun,
}

pub(super) fn fix_and_verify(
    options: &AgentTaskPromotionRequest,
    root: &Path,
    original: &AgentTaskCandidate,
    gates: &PromotionGateRun,
    store: &homeboy_core::observation::ObservationStore,
) -> Result<Option<FormattedCandidate>> {
    let Some((program, _)) = lint_scope::generated_component_lint(&options.gates) else {
        return Ok(None);
    };
    let offset = usize::from(options.gates.test_execution_plan.is_some());
    let Some(gate) = options
        .gates
        .verify
        .iter()
        .position(|gate| gate == program)
        .and_then(|index| gates.deterministic_gates.get(index + offset))
        .filter(|gate| gate.rejected_candidate())
    else {
        return Ok(None);
    };
    if promotion_cancellation()() {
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
    let root = homeboy_core::git::repo_root(root).unwrap_or_else(|| root.to_path_buf());
    let formatted = format_candidate(options, &root, original, &command, store);
    let Ok(Some((candidate, files))) = formatted else {
        return Ok(None);
    };
    // Local gates still execute in the destination, with its ordinary setup.
    // Stage the speculative tree for one round; restore the original index and
    // worktree on every non-passing outcome, even if the round returned an error.
    let snapshot = GateWorkspaceSnapshot::capture(&root)?;
    let checked = (|| {
        run_git_trimmed(
            &root,
            &[
                "read-tree",
                "-u",
                "-m",
                &original.tree_sha,
                &candidate.tree_sha,
            ],
        )?;
        let fingerprint = super::super::candidate_fingerprint(&root.display().to_string())?;
        let changed_files = candidate_changed_files(&root, &candidate)?;
        let mut rerun = options.clone();
        rerun.gates.execution_policy = AgentTaskGateExecutionPolicy::ContinueAll;
        let gates = verdict::without_reuse(|| {
            run_promotion_gates(&rerun, &root, Some(&fingerprint), Some(&candidate), store)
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
        Ok::<_, Error>(Some(FormattedCandidate {
            candidate,
            files,
            changed_files,
            fingerprint,
            gates,
        }))
    })();
    if let Ok(Some(formatted)) = checked {
        return Ok(Some(formatted));
    }
    snapshot.restore(&root)?;
    Ok(None)
}

fn format_candidate(
    options: &AgentTaskPromotionRequest,
    root: &Path,
    original: &AgentTaskCandidate,
    command: &str,
    store: &homeboy_core::observation::ObservationStore,
) -> Result<Option<(AgentTaskCandidate, Vec<String>)>> {
    let Some(checkout) = CandidateGateCheckout::materialize(
        root,
        options
            .source_run_id
            .as_deref()
            .unwrap_or("unrecorded-promotion"),
        None,
        Some(original),
        store,
    )?
    else {
        return Ok(None);
    };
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
