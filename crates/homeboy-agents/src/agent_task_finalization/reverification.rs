use std::path::Path;

use homeboy_core::cook_status::GateVerdict;
use homeboy_core::gate::{HomeboyGateResult, HomeboyGateStatus};
use homeboy_core::git::{replay_onto, run_git, run_git_trimmed, Replay};
use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};

use super::target::PublicationTarget;
use super::{
    AgentTaskPrFinalizationBackend, AgentTaskPrFinalizationOptions, PublicationBaseMove,
    RealAgentTaskPrFinalizationBackend,
};
use crate::agent_task::AgentTaskCandidate;
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
use crate::agent_task_promotion::AgentTaskPromotionReport;
use crate::agent_task_review_dossier::AgentTaskReviewVerifiedCommand;
use crate::agent_task_service::CookDeliveryBlockerCode;

/// What happened to the publication target between gating and publication:
/// the one verdict finalization publishes, settles or refuses on (#20389).
#[derive(Debug, Clone, PartialEq)]
pub enum TargetMove {
    /// The target still sits on the gated base: publish the gated candidate.
    Unmoved,
    /// The target only advanced, by `target_commits` commits touching none of
    /// the candidate's files, and the candidate replays cleanly onto it: its
    /// original gate results stay its verdict (#20562).
    Disjoint {
        commit: String,
        changed_files: Vec<String>,
        target_commits: u64,
    },
    /// The live tip `tip` already holds the candidate's changes.
    Contained { tip: String },
    /// The candidate does not replay onto the live tip `tip` at `paths`.
    Conflict { tip: String, paths: Vec<String> },
    /// The replay onto the live tip has a green verdict, either from re-running
    /// the gates or from reusing the durable verdict for the exact same tree.
    Reverified {
        commit: String,
        changed_files: Vec<String>,
        gates_reran: bool,
        gates: Vec<HomeboyGateResult>,
        verified_commands: Vec<AgentTaskReviewVerifiedCommand>,
    },
    /// The replay onto the live tip re-ran its gates and one ran red.
    Red { gates: Vec<HomeboyGateResult> },
    /// A clean replay whose target gates did not run: they were explicitly
    /// deferred, or the candidate's own gates already rejected it (#21229).
    Skipped {
        commit: String,
        changed_files: Vec<String>,
        base_move: PublicationBaseMove,
    },
    /// Re-verification reached no verdict: the `blocked` gates never
    /// executed, or (manual finalization) there is no gate contract to run.
    Unverifiable { blocked: Vec<HomeboyGateResult> },
}

/// The typed `error.details["target_move"]` a non-publishing verdict carries,
/// read by delivery for the blocker's `cause` and `paths` and to settle a
/// contained candidate as superseded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TargetMoveRefusal {
    /// `target_move.<verdict>`: the blocker's `cause`.
    pub(crate) cause: String,
    /// The publication target's branch: the PR head for a PR-head target.
    pub(crate) branch: String,
    pub(crate) tip: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) paths: Vec<String>,
    pub(crate) candidate_sha: String,
}

const TARGET_MOVE_KEY: &str = "target_move";

impl TargetMoveRefusal {
    pub(crate) fn of_error(error: &Error) -> Option<Self> {
        serde_json::from_value(error.details.get(TARGET_MOVE_KEY)?.clone()).ok()
    }
}

impl TargetMove {
    /// The typed refusal of a verdict that does not publish, marked with its
    /// one delivery blocker code; `None` for a verdict that publishes.
    pub(crate) fn refusal(
        &self,
        target: &PublicationTarget,
        candidate_sha: &str,
        run_id: &str,
    ) -> Option<Error> {
        let branch = target.branch.as_str();
        let live = target.live_sha.clone().unwrap_or_default();
        let (verdict, code, mut error, tip, paths) = match self {
            Self::Unmoved
            | Self::Disjoint { .. }
            | Self::Reverified { .. }
            | Self::Skipped { .. } => return None,
            Self::Contained { tip } => (
                "contained",
                CookDeliveryBlockerCode::ResolvedExternally,
                Error::invalid_argument(
                    "candidate",
                    format!(
                        "the current target `{branch}` at {tip} already contains the Cook changes"
                    ),
                ),
                tip.clone(),
                Vec::new(),
            ),
            Self::Conflict { tip, paths } => {
                let next = format!(
                    "homeboy agent-task recover {}",
                    homeboy_core::error::posix_quote_arg(run_id)
                );
                let mut error = Error::validation_invalid_argument(
                    "candidate",
                    format!(
                        "candidate {candidate_sha} conflicts with the moved target `{branch}` at {tip} on {}; repair it with `{next}`",
                        paths.join(", ")
                    ),
                    None,
                    Some(vec![next.clone()]),
                );
                error.details["next_command"] = serde_json::Value::String(next);
                (
                    "conflict",
                    CookDeliveryBlockerCode::BaseConflict,
                    error,
                    tip.clone(),
                    paths.clone(),
                )
            }
            Self::Red { gates } => {
                let mut error = super::validate_finalization_gates(gates)
                    .err()
                    .unwrap_or_else(|| {
                        Error::validation_invalid_argument(
                            "gate_results",
                            "re-verification reported no red gate",
                            None,
                            None,
                        )
                    });
                error.message = format!(
                    "re-verification on the moved target `{branch}` at {live} is red: {}",
                    error.message
                );
                (
                    "red",
                    CookDeliveryBlockerCode::Gate(GateVerdict::GateFailed),
                    error,
                    live,
                    Vec::new(),
                )
            }
            Self::Unverifiable { blocked } => (
                "unverifiable",
                CookDeliveryBlockerCode::Gate(GateVerdict::GateEnvironmentUnavailable),
                unverifiable(blocked, branch, &live, run_id),
                live,
                Vec::new(),
            ),
        };
        error.details[TARGET_MOVE_KEY] = serde_json::to_value(TargetMoveRefusal {
            cause: format!("target_move.{verdict}"),
            branch: branch.to_string(),
            tip,
            paths,
            candidate_sha: candidate_sha.to_string(),
        })
        .expect("a target-move refusal always serializes");
        Some(code.mark(error))
    }
}

/// A re-verification whose gates never executed reached no verdict, so it is
/// neither green nor red: name each gate's cause and the recovery (#20304).
fn unverifiable(blocked: &[HomeboyGateResult], branch: &str, tip: &str, run_id: &str) -> Error {
    let suffix = format!("; {}", crate::agent_task_gate::NON_EXECUTION_NEXT_STEP);
    let causes: Vec<_> = blocked
        .iter()
        .map(|gate| {
            let reason = gate.summary.trim_end_matches(suffix.as_str()).trim();
            let reason = if reason.is_empty() {
                "the gate did not execute and recorded no cause"
            } else {
                reason
            };
            serde_json::json!({ "id": gate.id, "name": gate.name, "reason": reason })
        })
        .collect();
    let named = causes
        .iter()
        .map(|cause| {
            format!(
                "{}: {}",
                cause["name"].as_str().unwrap_or_default(),
                cause["reason"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let next_command = format!(
        "homeboy agent-task recover {} --regate",
        homeboy_core::error::posix_quote_arg(run_id)
    );
    let mut error = Error::validation_invalid_argument(
        "publication_base_reverification",
        format!(
            "re-verification on the moved target `{branch}` at {tip} could not execute {} gate(s) and reached no verdict: {named}; the candidate's original gates stay green. Resolve the cause, then run `{next_command}`",
            blocked.len()
        ),
        Some(run_id.to_string()),
        Some(vec![next_command.clone()]),
    )
    .with_retryable(true);
    error.details["blocked_gates"] = serde_json::json!(causes);
    error.details["next_command"] = serde_json::json!(next_command);
    error
}

/// Reconcile the gated `candidate` (its publication commit `original_commit`
/// on `gated_base`) with the live publication `target`.
///
/// One replay onto the live tip decides containment and conflict. A target
/// that only advanced by commits sharing no path with the candidate publishes
/// the replay as is; otherwise the replay is re-verified through `verify`
/// against the durable `promotion`'s gate contract. A candidate its own gates
/// rejected reaches here only to publish its opt-in draft: it runs no gate and
/// keeps its red verdict (#21229). A manual finalization (no `promotion`) has
/// no contract to re-run, so that is `Unverifiable`.
#[expect(
    clippy::too_many_arguments,
    reason = "replay uses the publication route and the gated candidate's contract"
)]
pub(super) fn reconcile_with_target(
    connection: &super::PublicationConnection,
    options: &AgentTaskPrFinalizationOptions,
    target: &PublicationTarget,
    candidate: &AgentTaskCandidate,
    gated_base: &str,
    original_commit: &str,
    promotion: Option<&AgentTaskPromotionReport>,
    verify: impl FnOnce(
        &AgentTaskPromotionReport,
        &AgentTaskCandidate,
    ) -> Result<AgentTaskPromotionReport>,
) -> Result<TargetMove> {
    let Some(live) = target.moved_from(gated_base) else {
        return Ok(TargetMove::Unmoved);
    };
    RealAgentTaskPrFinalizationBackend.resolve_verified_base(&options.path, live)?;
    let root = Path::new(&options.path);
    // Only the candidate's own delta on its gated base is replayed, never a
    // commit a rewritten target dropped beneath it (#20406).
    let replay = replay_onto(root, Some(gated_base), live, original_commit)?;
    if replay.is_contained_in(root, live)? {
        return Ok(TargetMove::Contained {
            tip: live.to_string(),
        });
    }
    let tree = match replay {
        Replay::Clean { tree } => tree,
        Replay::Conflict { paths } => {
            return Ok(TargetMove::Conflict {
                tip: live.to_string(),
                paths,
            })
        }
    };
    let disjoint = disjoint_target_commits(root, target, gated_base, live, original_commit)?;
    if disjoint.is_none() && promotion.is_none() {
        return Ok(TargetMove::Unverifiable {
            blocked: Vec::new(),
        });
    }
    let mut replayed = AgentTaskCandidate {
        excluded_dependency_paths: candidate.excluded_dependency_paths,
        base_sha: live.to_string(),
        candidate_sha: original_commit.to_string(),
        tree_sha: tree,
    };
    let dates =
        RealAgentTaskPrFinalizationBackend.candidate_dates(&options.path, original_commit)?;
    let commit = RealAgentTaskPrFinalizationBackend.publish_tree(
        connection,
        &options.path,
        &replayed,
        live,
        options.head.as_deref(),
        &options.commit_message,
        &dates,
    )?;
    // The replay carries exactly the gated candidate's own change, not
    // anything the merge picked up beneath it (#20406).
    super::publication_write::ensure_delta_equivalent(
        root,
        candidate,
        &commit,
        connection
            .own_remote_ref(options.head.as_deref())
            .as_deref(),
    )?;
    let changed_files = changed_paths(root, live, &commit)?;
    let promotion = match (disjoint, promotion) {
        (Some(target_commits), _) => {
            return Ok(TargetMove::Disjoint {
                commit,
                changed_files,
                target_commits,
            })
        }
        (None, Some(promotion)) => promotion,
        (None, None) => unreachable!("a manual finalization returned before publishing"),
    };
    use crate::agent_task_review_dossier::verified_commands_from_promotion;
    // A new parent or commit identity is not a new candidate tree. The
    // disjoint path already reused the verdict above; exact tree identity
    // also permits reuse when divergence is unknown or the target was rewritten.
    if promotion.applied_with_passing_verdict()
        && promotion
            .candidate
            .as_ref()
            .is_some_and(|gated| gated.tree_sha == replayed.tree_sha)
    {
        return Ok(TargetMove::Reverified {
            commit,
            changed_files,
            gates_reran: false,
            gates: promotion.gate_results.clone(),
            verified_commands: verified_commands_from_promotion(promotion),
        });
    }
    let skipped = if promotion.rejected_by_gates() {
        Some(PublicationBaseMove::NotReverified)
    } else {
        options
            .reverification_skip
            .as_ref()
            .filter(|skip| promotion.applied_with_passing_verdict() && skip.covers(target))
            .map(|skip| skip.base_move())
    };
    if let Some(base_move) = skipped {
        return Ok(TargetMove::Skipped {
            commit,
            changed_files,
            base_move,
        });
    }
    replayed.candidate_sha.clone_from(&commit);
    let mut verified = verify(promotion, &replayed)?;
    // A prerequisite that could not execute can also leave dependent gates
    // skipped. Those skips did not judge the replay either.
    for gate in &mut verified.gate_results {
        if verified
            .deterministic_gates
            .iter()
            .any(|detail| detail.id == gate.id && detail.environment_unavailable())
        {
            gate.status = HomeboyGateStatus::Blocked;
        }
    }
    let non_retryable = verified
        .finalization_blocking_gates()
        .any(|gate| gate.non_retryable_lab_failure());
    let verified_commands = verified_commands_from_promotion(&verified);
    let verdict = reverified_verdict(
        commit,
        changed_files,
        verified.gate_results,
        verified_commands,
    );
    if non_retryable {
        // A continuation must not replace a still-owned job or reset an
        // exhausted readmission budget. Keep the typed refusal for delivery.
        if let Some(error) = verdict.refusal(target, &candidate.candidate_sha, &options.run_id) {
            return Err(error.with_retryable(false));
        }
    }
    Ok(verdict)
}

/// The verdict of gates re-run on the replay `commit`: a gate that never
/// executed with none judged red reached no verdict, any other non-green
/// gate is red.
pub(super) fn reverified_verdict(
    commit: String,
    changed_files: Vec<String>,
    gates: Vec<HomeboyGateResult>,
    verified_commands: Vec<AgentTaskReviewVerifiedCommand>,
) -> TargetMove {
    let blocked: Vec<_> = gates
        .iter()
        .filter(|gate| gate.status == HomeboyGateStatus::Blocked)
        .cloned()
        .collect();
    let judged_red = gates.iter().any(|gate| {
        !matches!(
            gate.status,
            HomeboyGateStatus::Passed | HomeboyGateStatus::Blocked
        ) && !(gate.status == HomeboyGateStatus::Skipped
            && gate.evidence["skip_reason"]["blocking_gate_id"]
                .as_str()
                .is_some_and(|id| blocked.iter().any(|blocker| blocker.id == id)))
    });
    if !blocked.is_empty() && !judged_red {
        return TargetMove::Unverifiable { blocked };
    }
    if super::validate_finalization_gates(&gates).is_err() {
        return TargetMove::Red { gates };
    }
    TargetMove::Reverified {
        commit,
        changed_files,
        gates_reran: true,
        gates,
        verified_commands,
    }
}

/// The commits the target gained when its move is a pure advance whose
/// commits share no changed path with the candidate; `None` when the target
/// was rewritten, its distance is unknown, or the paths overlap.
fn disjoint_target_commits(
    root: &Path,
    target: &PublicationTarget,
    gated_base: &str,
    live: &str,
    commit: &str,
) -> Result<Option<u64>> {
    let (Some(0), Some(target_commits @ 1..)) = (target.ahead, target.behind_by) else {
        return Ok(None);
    };
    let moved = changed_paths(root, gated_base, live)?;
    let own = changed_paths(root, gated_base, commit)?;
    Ok((!moved.iter().any(|path| own.contains(path))).then_some(target_commits))
}

/// Run the durable promotion's gate contract on the replayed `candidate` in
/// a detached worktree of it, recording the re-verification on the attempt.
pub(super) fn run_publication_gates(
    options: &AgentTaskPrFinalizationOptions,
    promotion: &AgentTaskPromotionReport,
    candidate: &AgentTaskCandidate,
    lifecycle_store: &AgentTaskLifecycleStore,
) -> Result<AgentTaskPromotionReport> {
    let root = Path::new(&options.path);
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
    let gates = match &options.reverification {
        Some(inputs) => inputs.apply(gates),
        None => gates,
    };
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
            &candidate.candidate_sha,
        ],
        "materialize publication candidate",
    )?;
    if options.reverification.is_some() {
        lifecycle_store.supersede_continuation_cancellation(&options.run_id)?;
    }
    // Read surfaces report the live driver as re-verifying, never as a
    // publication that was not attempted (#20562).
    crate::agent_task_lifecycle::begin_publication_reverification_in_store(
        lifecycle_store,
        &options.run_id,
        &candidate.base_sha,
        gates.gate_environment.lab_runner.as_deref(),
    )?;
    let verified = crate::agent_task_promotion::verify_publication_candidate(
        promotion,
        gates,
        &path,
        candidate,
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
    Ok(verified)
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
    // Re-verification finishes work no gate has rejected (its gates passed, or
    // an operator waived blocked ones): its Lab jobs are admitted ahead of
    // first-run gates (#20562).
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
