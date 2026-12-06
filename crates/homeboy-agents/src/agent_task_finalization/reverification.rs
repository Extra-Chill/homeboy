use std::path::Path;

use homeboy_core::git::{run_git, run_git_trimmed};
use homeboy_core::{Error, Result};

use super::{
    AgentTaskPrFinalizationBackend, AgentTaskPrFinalizationOptions, AgentTaskReverifiedPublication,
    RealAgentTaskPrFinalizationBackend,
};
use crate::agent_task::AgentTaskCandidate;
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
use crate::agent_task_promotion::AgentTaskPromotionReport;

/// Error detail naming the live target tip that already contains the
/// candidate, read by the Cook's external-resolution owner.
pub(crate) const TARGET_CONTAINS_CANDIDATE_KEY: &str = "target_contains_candidate";

pub(super) fn reverify(
    options: &AgentTaskPrFinalizationOptions,
    promotion: &AgentTaskPromotionReport,
    live_base: &str,
    original_commit: &str,
    lifecycle_store: &AgentTaskLifecycleStore,
) -> Result<AgentTaskReverifiedPublication> {
    let root = Path::new(&options.path);
    let tree = run_git_trimmed(
        root,
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            live_base,
            original_commit,
        ],
    )?;
    let mut candidate = AgentTaskCandidate {
        base_sha: live_base.to_string(),
        candidate_sha: original_commit.to_string(),
        tree_sha: tree,
    };
    let dates =
        RealAgentTaskPrFinalizationBackend.candidate_dates(&options.path, original_commit)?;
    let commit_sha = RealAgentTaskPrFinalizationBackend.publish_tree(
        &options.path,
        &candidate,
        live_base,
        &options.commit_message,
        &dates,
    )?;
    candidate.candidate_sha.clone_from(&commit_sha);
    let changed_files = run_git_trimmed(
        root,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            live_base,
            &commit_sha,
        ],
    )?
    .lines()
    .map(str::to_string)
    .collect::<Vec<_>>();
    if changed_files.is_empty() {
        // The target already holds the candidate: a resolution of the task,
        // not a publication failure. The Cook settles it as superseded with
        // the containing tip as evidence (#20302).
        let candidate_sha = promotion
            .candidate
            .as_ref()
            .map_or(original_commit, |candidate| &candidate.candidate_sha);
        let mut error = Error::invalid_argument(
            "candidate",
            "the current target already contains the Cook changes",
        );
        error.details[TARGET_CONTAINS_CANDIDATE_KEY] = serde_json::json!({
            "base_sha": live_base,
            "candidate_sha": candidate_sha,
        });
        return Err(error);
    }
    // Read only once the target is known to need the candidate: a target
    // that already contains it settles as superseded without a gate replay.
    let gates = publication_gate_contract(promotion)?;
    let store = lifecycle_store.open_observation_initialized()?;
    let dir = tempfile::tempdir().map_err(|error| Error::internal_io(error.to_string(), None))?;
    let path = dir.path().join("candidate");
    let checkout = path.to_string_lossy();
    run_git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            "--quiet",
            &checkout,
            &commit_sha,
        ],
        "materialize publication candidate",
    )?;
    let verified = crate::agent_task_promotion::verify_publication_candidate(
        promotion, gates, &path, &candidate, &store,
    );
    let cleanup = run_git(
        root,
        &["worktree", "remove", "--force", &checkout],
        "remove publication verification worktree",
    );
    let verified = verified?;
    cleanup?;
    Ok(AgentTaskReverifiedPublication {
        commit_sha,
        changed_files,
        verified_commands: crate::agent_task_review_dossier::verified_commands_from_promotion(
            &verified,
        ),
        gate_results: verified.gate_results,
    })
}

/// The gate contract a publication re-verification replays: the promotion's
/// recorded contract, placed where its passing gates actually ran.
///
/// A contract that leaves placement to per-command resolution re-resolves it
/// in the recovering process, which need not resolve it as the process that
/// gated the candidate did. Each passing gate report records the Lab runner
/// it ran on; re-verification keeps that placement so a moved target is
/// judged where the original verdict was reached (#20304).
fn publication_gate_contract(
    promotion: &AgentTaskPromotionReport,
) -> Result<crate::agent_task_gate::VerifyGateOptions> {
    let recorded = promotion
        .provenance
        .pointer("/resume_contract/gates")
        .cloned()
        .ok_or_else(|| {
            Error::invalid_argument(
                "publication_base",
                "promotion has no replayable gate contract",
            )
        })?;
    let mut gates: crate::agent_task_gate::VerifyGateOptions = serde_json::from_value(recorded)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    if gates.gate_environment.lab_runner.is_none() {
        let mut runners = promotion
            .deterministic_gates
            .iter()
            .filter(|gate| gate.status == crate::agent_task_gate::AgentTaskGateStatus::Succeeded)
            .map(|gate| gate.environment.lab_runner.as_deref());
        if let Some(Some(first)) = runners.next() {
            if runners.all(|runner| runner == Some(first)) {
                gates.gate_environment.lab_runner = Some(first.to_string());
            }
        }
    }
    Ok(gates)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn promotion(
        contract: serde_json::Value,
        runners: &[Option<&str>],
    ) -> AgentTaskPromotionReport {
        let gates: Vec<_> = runners
            .iter()
            .enumerate()
            .map(|(index, runner)| {
                serde_json::json!({
                    "id": format!("gate-{}", index + 1),
                    "command": ["cargo", "test"],
                    "status": "succeeded",
                    "exit_code": 0,
                    "environment": {"lab_runner": runner},
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "status": "applied",
            "source": {"kind": "aggregate", "task_id": "task", "run_id": "cook-1"},
            "to_worktree": "worktree",
            "target": {"worktree": "worktree", "path": "/repo"},
            "operator_notification": {"status": "completed", "message": "complete"},
            "provenance": {"resume_contract": {"gates": contract}},
            "deterministic_gates": gates,
        }))
        .expect("promotion")
    }

    /// #20304: a contract that left placement to the gate commands replays on
    /// the Lab runner its passing gates ran on, not wherever the recovering
    /// process re-resolves it.
    #[test]
    fn reverification_replays_on_the_runner_the_passing_gates_ran_on() {
        let contract = serde_json::json!({"verify": ["cargo test"]});
        let placed = |runners: &[Option<&str>]| {
            publication_gate_contract(&promotion(contract.clone(), runners))
                .unwrap()
                .gate_environment
                .lab_runner
        };
        assert_eq!(
            placed(&[Some("lab-1"), Some("lab-1")]).as_deref(),
            Some("lab-1")
        );
        // Local or split placements keep per-command resolution.
        assert_eq!(placed(&[None]), None);
        assert_eq!(placed(&[Some("lab-1"), Some("lab-2")]), None);
        assert_eq!(placed(&[Some("lab-1"), None]), None);
        // An explicit recorded placement always wins.
        let explicit = serde_json::json!({
            "verify": ["cargo test"],
            "gate_environment": {"lab_runner": "lab-explicit"},
        });
        assert_eq!(
            publication_gate_contract(&promotion(explicit, &[Some("lab-1")]))
                .unwrap()
                .gate_environment
                .lab_runner
                .as_deref(),
            Some("lab-explicit")
        );
        let mut missing = promotion(contract, &[Some("lab-1")]);
        missing.provenance = serde_json::json!({});
        assert!(publication_gate_contract(&missing).is_err());
    }
}
