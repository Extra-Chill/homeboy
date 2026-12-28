//! The Cook layer's settlement verdict for terminal-run retention (#20430).
//!
//! Only the Cook layer knows which attempts Cook, recovery and publication
//! still own, and when a Cook directory can be removed.

use std::path::Path;
use std::time::Instant;

use homeboy_core::observation::runs_service::{
    register_cook_retention_provider, CookRetentionProvider, CookRetentionWalk,
};
use homeboy_core::observation::RunRecord;
use homeboy_core::Result;
use homeboy_lifecycle_contract::RunExecutionState;

use super::cook_delivery_artifacts::{recorded_finalization_receipt, recorded_promotion_history};
use super::cook_recipe::{observe_continuation_state, CookContinuationState, CookRecipeStore};
use super::CookDelivery;
use crate::agent_task::AgentTaskCandidate;
use crate::agent_task_lifecycle::{AgentTaskLifecycleStore, AgentTaskRunRecord};

/// Whether the Cook stored as `cook_id` has settled: its recipe is readable,
/// every attempt it declares is gone from the store, it owns no live run or
/// continuation ([`super::cook::cook_live_run_in_store`]), and no controller
/// holds its driver lock. Anything unreadable keeps the Cook.
pub(crate) fn cook_settled_in_store(
    lifecycle: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<bool> {
    let recipes = CookRecipeStore::for_lifecycle_store(lifecycle);
    let Ok(recipe) = recipes.load_recipe(cook_id) else {
        return Ok(false);
    };
    for attempt in &recipe.attempts {
        if lifecycle.record_exists(&attempt.run_id)? {
            return Ok(false);
        }
    }
    if super::cook::cook_live_run_in_store(lifecycle, cook_id).is_some() {
        return Ok(false);
    }
    Ok(!recipes.cook_driver_held(cook_id)?)
}

struct CookSettlementVerdict;

impl CookRetentionProvider for CookSettlementVerdict {
    fn cook_settled(&self, data_root: &Path, cook_id: &str) -> Result<bool> {
        cook_settled_in_store(&lifecycle_in_root(data_root), cook_id)
    }

    fn run_ended(&self, data_root: &Path, run: &RunRecord) -> bool {
        run.metadata_json.get("agent_task_run").is_none()
            || lifecycle_in_root(data_root)
                .decode_run(run)
                .is_ok_and(|record| attempt_ended(data_root, &record))
    }

    fn retains_run(&self, data_root: &Path, run: &RunRecord, walk: &mut CookRetentionWalk) -> bool {
        if run.metadata_json.get("agent_task_run").is_none() {
            return false;
        }
        let Ok(record) = lifecycle_in_root(data_root).decode_run(run) else {
            return true;
        };
        let delivery = record.cook_delivery().delivery();
        let publication = delivery
            .as_ref()
            .and_then(|delivery| Some((delivery, delivery.pr_url()?)));
        if publication.is_none() && record.state() == RunExecutionState::CandidateRecoverable {
            return true;
        }
        !attempt_ended(data_root, &record)
            || publication.is_some_and(|(delivery, pr)| {
                !publication_carries_candidate(&record, delivery) || !publication_settled(pr, walk)
            })
    }
}

/// Whether `record` reached a known terminal state and no continuation, driver
/// or live attempt still carries its Cook. Anything unreadable answers no.
fn attempt_ended(data_root: &Path, record: &AgentTaskRunRecord) -> bool {
    let state = record.state();
    if !state.is_terminal() || state == RunExecutionState::Unknown {
        return false;
    }
    let Some(cook_id) = record.cook_id() else {
        return true;
    };
    let lifecycle = lifecycle_in_root(data_root);
    matches!(
        observe_continuation_state(record, cook_id),
        Ok(CookContinuationState::Absent
            | CookContinuationState::Failed
            | CookContinuationState::Cancelled
            | CookContinuationState::Completed)
    ) && matches!(
        CookRecipeStore::for_lifecycle_store(&lifecycle).cook_driver_held(cook_id),
        Ok(false)
    ) && super::cook::cook_live_run_in_store(&lifecycle, cook_id).is_none()
}

fn lifecycle_in_root(data_root: &Path) -> AgentTaskLifecycleStore {
    // Prefer the installation's own roots so locks match the writers' locks.
    AgentTaskLifecycleStore::from_environment()
        .ok()
        .filter(|store| store.roots().data() == data_root)
        .unwrap_or_else(|| AgentTaskLifecycleStore::from_data_root(data_root.to_path_buf()))
}

/// Whether the run's pull request carries every candidate the run holds, so
/// its commits stay recoverable from the pull request. Anything unproven
/// answers no.
fn publication_carries_candidate(record: &AgentTaskRunRecord, delivery: &CookDelivery) -> bool {
    let Ok(history) = recorded_promotion_history(record.cook_delivery()) else {
        return false;
    };
    let promoted: Vec<AgentTaskCandidate> = history
        .unwrap_or_default()
        .iter()
        .filter_map(|promotion| serde_json::from_value(promotion["candidate"].clone()).ok())
        .chain(
            delivery
                .candidate
                .as_ref()
                .and_then(|candidate| candidate.candidate.clone()),
        )
        .collect();
    let harvested = record
        .candidate()
        .filter(|_| record.has_harvested_candidate());
    let Some(latest) = promoted.last().or(harvested) else {
        // Without a recorded candidate only a recoverable run claims to hold one.
        return record.state() != RunExecutionState::CandidateRecoverable;
    };
    let was_promoted = |sha: &str| {
        promoted
            .iter()
            .any(|candidate| candidate.candidate_sha == sha)
    };
    let receipt = recorded_finalization_receipt(record.cook_delivery());
    let published_tree = receipt
        .and_then(|receipt| receipt.pointer("/publication_proof/binding/candidate_tree"))
        .and_then(|tree| tree.as_str());
    let is_published = |candidate: &AgentTaskCandidate| {
        !candidate.tree_sha.is_empty() && published_tree == Some(candidate.tree_sha.as_str())
    };
    // A candidate harvested or adopted after the publication and never promoted.
    if harvested.is_some_and(|candidate| {
        !was_promoted(&candidate.candidate_sha) && !is_published(candidate)
    }) || record
        .candidate_adoption()
        .is_some_and(|adoption| !was_promoted(&adoption.candidate_sha))
    {
        return false;
    }
    // Publication onto a moved target rewrites the tree. The receipt then
    // still belongs to the candidate when the run only ever promoted one.
    is_published(latest)
        || (delivery.published()
            && !promoted.is_empty()
            && receipt.is_some_and(|receipt| receipt["manual_finalization"] != true)
            && promoted
                .iter()
                .all(|candidate| candidate.tree_sha == latest.tree_sha))
}

/// Whether the pull request is merged or closed; GitHub keeps the commits of
/// both under `refs/pull/<n>/head`. An unavailable or unknown answer is not
/// settled. Each pull request is asked about once per walk.
fn publication_settled(pr: &str, walk: &mut CookRetentionWalk) -> bool {
    let Ok(pr) = super::cook_recovery::published_feedback_pr_url(pr) else {
        return false;
    };
    if let Some(settled) = walk.settled_publications.get(pr) {
        return *settled;
    }
    let settled = Instant::now() < walk.deadline
        && homeboy_core::git::GhClient::for_url(pr)
            .and_then(|client| {
                client.output_noninteractive_until(
                    &["pr", "view", pr, "--json", "state"],
                    walk.deadline,
                    16 * 1024,
                )
            })
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| serde_json::from_slice::<serde_json::Value>(&output.stdout).ok())
            .is_some_and(|value| matches!(value["state"].as_str(), Some("MERGED" | "CLOSED")));
    walk.settled_publications.insert(pr.to_string(), settled);
    settled
}

/// Register the Cook settlement verdict with terminal-run retention.
pub fn register_cook_retention() {
    register_cook_retention_provider(Box::new(CookSettlementVerdict));
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeSet;

    use homeboy_core::observation::runs_service::{
        retain_terminal_runs, TerminalRunRetentionOptions,
    };
    use homeboy_core::observation::TerminalRunAgePolicy;
    use serde_json::{json, Value};

    use super::*;
    use crate::agent_task_scheduler::AgentTaskPlan;

    fn candidate(name: &str) -> Value {
        json!({
            "base_sha": "base",
            "candidate_sha": format!("{name}-commit"),
            "tree_sha": format!("{name}-tree"),
        })
    }

    /// Artifacts of a run that promoted `promoted` in order and published
    /// `published_tree` to `pr`.
    fn delivery(promoted: &[&str], pr: Option<&str>, published_tree: &str) -> Value {
        let promotions: Vec<_> = promoted
            .iter()
            .map(|name| json!({"status": "applied", "candidate": candidate(name)}))
            .collect();
        json!({
            "promotion": promotions.last(),
            "promotions": promotions,
            "finalization": pr.map(|pr| json!({
                "status": "review_ready",
                "pr_url": pr,
                "publication_proof": {"binding": {
                    "candidate_sha": "published-commit",
                    "candidate_tree": published_tree,
                }},
            })),
        })
    }

    #[test]
    fn settled_pull_requests_release_the_runs_whose_candidate_they_carry() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let bin = home.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let log = home.path().join("gh.log");
            let _path = homeboy_core::test_support::EnvVarGuard::set(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            );
            homeboy_test_support::write_executable(
                &bin.join("gh"),
                &format!(
                    "#!/bin/sh\necho \"$3\" >> '{}'\ncase \"$3\" in\n*/1) echo '{{\"state\":\"MERGED\"}}';;\n*/2) echo '{{\"state\":\"CLOSED\"}}';;\n*/3) echo '{{\"state\":\"OPEN\"}}';;\n*) exit 1;;\nesac\n",
                    log.display()
                ),
                0o755,
            )
            .unwrap();
            register_cook_retention();
            let store = AgentTaskLifecycleStore::from_environment().unwrap();
            let mut kept = BTreeSet::new();
            let mut released = BTreeSet::new();
            let mut seed = |id: String,
                            state,
                            delivery: super::super::CookDeliveryRecord,
                            harvested: &str,
                            keep: bool| {
                store
                    .submit_plan_with_runtime_admission(
                        &AgentTaskPlan::new("retention", Vec::new()),
                        &id,
                        |_| Ok(json!({})),
                    )
                    .unwrap();
                store
                    .rewrite_record_for_test(&id, |record| {
                        record.set_state_for_test(state);
                        *record.candidate_for_test() =
                            serde_json::from_value(candidate(harvested)).ok();
                        *record.cook_delivery_for_test() = delivery;
                    })
                    .unwrap();
                // An unfinalized worktree record never holds an ended run.
                homeboy_core::worktree::record_active_for_run_at_for_test(
                    &id,
                    &home.path().join("gone").join(&id),
                    &id,
                );
                if keep { &mut kept } else { &mut released }.insert(id);
            };
            let recorded = super::super::cook_delivery_for_test;
            let pr = |number: u8| format!("https://github.com/example/fixture/pull/{number}");
            let recoverable = RunExecutionState::CandidateRecoverable;

            for state in [
                RunExecutionState::Succeeded,
                RunExecutionState::Failed,
                recoverable,
            ] {
                for (name, number, keep) in [
                    ("merged", Some(1), false),
                    ("closed", Some(2), false),
                    ("open", Some(3), true),
                    ("unavailable", Some(4), true),
                    ("none", None, state == recoverable),
                ] {
                    seed(
                        format!("{state:?}-{name}"),
                        state,
                        recorded(delivery(&["a"], number.map(pr).as_deref(), "a-tree")),
                        "a",
                        keep,
                    );
                }
            }
            // Publication onto a moved target changes the published tree.
            let merged = pr(1);
            let replayed = recorded(delivery(&["a"], Some(&merged), "replayed-tree"));
            seed("replayed".into(), recoverable, replayed.clone(), "a", false);
            // The pull request carries `a`; the run went on to promote or
            // harvest `b`.
            let newer = recorded(delivery(&["a", "b"], Some(&merged), "a-tree"));
            seed("newer-promoted".into(), recoverable, newer, "a", true);
            seed("newer-harvested".into(), recoverable, replayed, "b", true);

            retain_terminal_runs(
                TerminalRunRetentionOptions {
                    apply: true,
                    age_policy: TerminalRunAgePolicy::resolve(30, Some(0)),
                    limit: 100,
                    cursor: None,
                    deadline: None,
                },
                |_| {},
            )
            .unwrap();

            for (ids, exists) in [(&kept, true), (&released, false)] {
                for id in ids {
                    assert_eq!(store.record_exists(id).unwrap(), exists, "{id}");
                }
            }
            let mut asked: Vec<_> = std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
            asked.sort();
            assert_eq!(asked, [pr(1), pr(2), pr(3), pr(4)], "one call per PR");
        });
    }
}
