use std::path::Path;

use homeboy_core::git::{replay_onto, run_git, run_git_trimmed, Replay};
use homeboy_core::{Error, Result};

use super::{
    AgentTaskDisjointPublication, AgentTaskPrFinalizationBackend, AgentTaskPrFinalizationOptions,
    AgentTaskReverifiedPublication, RealAgentTaskPrFinalizationBackend,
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
    let replay = replay_onto(root, None, live_base, original_commit)?;
    if replay.is_contained_in(root, live_base)? {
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
    let tree = match replay {
        Replay::Clean { tree } => tree,
        Replay::Conflict { paths } => {
            return Err(Error::git_command_failed(format!(
                "candidate {original_commit} conflicts with the moved target {live_base} at {}",
                paths.join(", ")
            )))
        }
    };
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
        options.head.as_deref(),
        &options.commit_message,
        &dates,
    )?;
    candidate.candidate_sha.clone_from(&commit_sha);
    let changed_files = changed_paths(root, live_base, &commit_sha)?;
    // Resolved only once the target is known not to contain the candidate: a
    // superseded Cook needs no gate contract to settle (#20302).
    let recipe = crate::agent_task_service::CookRecipeStore::new(lifecycle_store.roots().clone())
        .load_recipe_for_attempt(&options.run_id, None)?;
    let gates = publication_gate_contract(
        promotion,
        recipe
            .as_ref()
            .map(|recipe| &recipe.gate_policy["gate_environment"]),
    )?;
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
    // Read surfaces report the live driver as re-verifying, never as a
    // publication that was not attempted (#20562).
    crate::agent_task_lifecycle::begin_publication_reverification_in_store(
        lifecycle_store,
        &options.run_id,
        live_base,
        gates.gate_environment.lab_runner.as_deref(),
    )?;
    let verified = crate::agent_task_promotion::verify_publication_candidate(
        promotion,
        gates,
        &path,
        &candidate,
        &store,
        lifecycle_store,
        &options.run_id,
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

/// The candidate `original_commit` (gated on `gated_base`) merged onto the
/// moved target tip `live_base` without re-running its gates, when that is
/// safe to skip (#20562): the target only advanced past `gated_base`, none of
/// its commits touch a file the candidate changes, and the merge is clean.
/// `None` sends the publication through re-verification instead, including
/// whenever the decision cannot be read.
pub(super) fn disjoint_publication(
    options: &AgentTaskPrFinalizationOptions,
    gated_base: &str,
    live_base: &str,
    original_commit: &str,
) -> Result<Option<AgentTaskDisjointPublication>> {
    let root = Path::new(&options.path);
    let Some((target_commits, tree)) = disjoint_merge(root, gated_base, live_base, original_commit)
    else {
        return Ok(None);
    };
    let candidate = AgentTaskCandidate {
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
        options.head.as_deref(),
        &options.commit_message,
        &dates,
    )?;
    let changed_files = changed_paths(root, live_base, &commit_sha)?;
    if changed_files.is_empty() {
        // The target already holds the candidate; re-verification owns that
        // resolution (#20302).
        return Ok(None);
    }
    Ok(Some(AgentTaskDisjointPublication {
        commit_sha,
        changed_files,
        target_commits,
    }))
}

/// The number of commits the target gained and the clean merged tree, when
/// the target delta and the candidate share no changed path.
fn disjoint_merge(
    root: &Path,
    gated_base: &str,
    live_base: &str,
    commit: &str,
) -> Option<(u64, String)> {
    let count = |range: String| -> Option<u64> {
        run_git_trimmed(root, &["rev-list", "--count", &range])
            .ok()?
            .parse()
            .ok()
    };
    // A rewritten target (the gated base is no longer on it) is not a delta.
    if count(format!("{live_base}..{gated_base}"))? != 0 {
        return None;
    }
    let target_commits = count(format!("{gated_base}..{live_base}"))?;
    let target = changed_paths(root, gated_base, live_base).ok()?;
    let candidate = changed_paths(root, gated_base, commit).ok()?;
    if target_commits == 0 || target.iter().any(|path| candidate.contains(path)) {
        return None;
    }
    match replay_onto(root, None, live_base, commit).ok()? {
        Replay::Clean { tree } => Some((target_commits, tree)),
        Replay::Conflict { .. } => None,
    }
}

fn changed_paths(root: &Path, from: &str, to: &str) -> Result<Vec<String>> {
    Ok(
        run_git_trimmed(root, &["diff", "--no-renames", "--name-only", from, to])?
            .lines()
            .map(str::to_string)
            .collect(),
    )
}

/// The gate contract a publication re-verification replays: the promotion's
/// recorded contract, placed where its passing gates actually ran.
///
/// A contract that leaves placement to per-command resolution re-resolves it
/// in the recovering process, which need not resolve it as the process that
/// gated the candidate did. Each passing gate report records the Lab runner
/// it ran on; re-verification keeps that placement so a moved target is
/// judged where the original verdict was reached (#20304).
///
/// Like a regate, re-verification admits no new component environment: a
/// contract recorded without the component's working directory or admitted
/// identity takes them from the Cook recipe's `recipe_environment` (#20314).
fn publication_gate_contract(
    promotion: &AgentTaskPromotionReport,
    recipe_environment: Option<&serde_json::Value>,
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
    if let Some(environment) = recipe_environment {
        if gates.gate_environment.component_cwd.is_none() {
            gates.gate_environment.component_cwd =
                environment["component_cwd"].as_str().map(str::to_owned);
        }
        if gates.gate_environment.admitted_component_id.is_none() {
            gates.gate_environment.admitted_component_id = environment["admitted_component_id"]
                .as_str()
                .map(str::to_owned);
        }
    }
    // Re-verification finishes work whose gates already passed once: its Lab
    // jobs are admitted ahead of first-run gates (#20562).
    gates.gate_environment.lab_priority = Some(homeboy_core::lab_capacity::LabPriority::High);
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
            publication_gate_contract(&promotion(contract.clone(), runners), None)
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
            publication_gate_contract(&promotion(explicit, &[Some("lab-1")]), None)
                .unwrap()
                .gate_environment
                .lab_runner
                .as_deref(),
            Some("lab-explicit")
        );
        let mut missing = promotion(contract, &[Some("lab-1")]);
        missing.provenance = serde_json::json!({});
        assert!(publication_gate_contract(&missing, None).is_err());
    }

    /// #20314: like a regate, re-verification reuses the Cook recipe's
    /// component environment when the recorded contract lacks it, and a value
    /// the contract recorded wins.
    #[test]
    fn reverification_reuses_the_recipe_component_environment() {
        let recipe = serde_json::json!({
            "component_cwd": "plugins/extrachill-events",
            "admitted_component_id": "extrachill-events",
        });
        let backfilled = publication_gate_contract(
            &promotion(serde_json::json!({"verify": ["cargo test"]}), &[None]),
            Some(&recipe),
        )
        .unwrap()
        .gate_environment;
        assert_eq!(
            backfilled.component_cwd.as_deref(),
            Some("plugins/extrachill-events")
        );
        assert_eq!(
            backfilled.admitted_component_id.as_deref(),
            Some("extrachill-events")
        );
        let recorded = publication_gate_contract(
            &promotion(
                serde_json::json!({
                    "verify": ["cargo test"],
                    "gate_environment": {"component_cwd": "plugins/recorded"},
                }),
                &[None],
            ),
            Some(&recipe),
        )
        .unwrap()
        .gate_environment;
        assert_eq!(recorded.component_cwd.as_deref(), Some("plugins/recorded"));
    }

    /// Cook workspaces are `blob:none` clones. Merging the candidate onto a
    /// moved target reads file contents the clone never fetched; they are
    /// fetched from the promisor remote instead of failing the merge.
    #[test]
    fn merge_onto_a_moved_target_fetches_missing_blobs_in_a_blobless_clone() {
        let dir = tempfile::tempdir().unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            homeboy_core::test_support::run_git_fixture_command(cwd, args)
        };
        let origin = dir.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Fixture"],
            &["config", "user.email", "fixture@example.invalid"],
            &["config", "uploadpack.allowFilter", "true"],
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        ] {
            git(&origin, args);
        }
        let lines = (1..=20).map(|n| format!("line {n}\n")).collect::<String>();
        std::fs::write(origin.join("shared.txt"), &lines).unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "base"]);
        let base = run_git_trimmed(&origin, &["rev-parse", "HEAD"]).unwrap();
        // The candidate edits the top of the shared file; the target then
        // moves by editing its bottom, so the merge needs every version.
        std::fs::write(
            origin.join("shared.txt"),
            lines.replace("line 1\n", "candidate\n"),
        )
        .unwrap();
        git(&origin, &["commit", "-qam", "candidate"]);
        let candidate = run_git_trimmed(&origin, &["rev-parse", "HEAD"]).unwrap();
        git(&origin, &["checkout", "-q", &base]);
        std::fs::write(
            origin.join("shared.txt"),
            lines.replace("line 20\n", "target\n"),
        )
        .unwrap();
        git(&origin, &["commit", "-qam", "target moved"]);
        let live = run_git_trimmed(&origin, &["rev-parse", "HEAD"]).unwrap();
        git(&origin, &["branch", "-q", "target"]);

        let clone = dir.path().join("clone");
        let url = format!("file://{}", origin.display());
        git(
            dir.path(),
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--filter=blob:none",
                &url,
                clone.to_str().unwrap(),
            ],
        );
        git(
            &clone,
            &[
                "fetch",
                "-q",
                "--filter=blob:none",
                "origin",
                &candidate,
                &live,
            ],
        );
        let missing = run_git_trimmed(
            &clone,
            &[
                "rev-list",
                "--objects",
                "--missing=print",
                &candidate,
                &live,
            ],
        )
        .unwrap();
        assert!(
            missing.lines().any(|line| line.starts_with('?')),
            "the clone starts without the blobs the merge reads: {missing}"
        );

        let Replay::Clean { tree } = replay_onto(&clone, None, &live, &candidate).unwrap() else {
            panic!("the candidate applies onto the moved target");
        };
        let merged = run_git_trimmed(&clone, &["show", &format!("{tree}:shared.txt")]).unwrap();
        assert!(merged.starts_with("candidate\n"), "{merged}");
        assert!(merged.ends_with("target"), "{merged}");
    }
}
