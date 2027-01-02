//! Fresh promotion must use Git objects, never patch evidence.
mod lint_formatting;
use super::super::promote::{
    promote_with_provider_and_checkpoint_in_observation_store, CandidateDestinationBaseMismatch,
    CandidateTreeMismatch,
};
use super::super::types::AgentTaskPromotionStatus;
use super::*;
use crate::agent_task::{AgentTaskCandidate, AgentTaskOutcome, AgentTaskOutcomeStatus};
use homeboy_core::cook_status::GateVerdict;
use serde_json::{json, Value};

fn fixture(
    test: impl FnOnce(&Path, AgentTaskCandidate, &homeboy_core::observation::ObservationStore),
) {
    let _home = gate_home();
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "destination"]);
    git(&repo, &["config", "user.email", "test@example.test"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("base"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "base"]);
    let base_sha = git_head(&repo, "HEAD");
    // Provider commits remain in the ancestry of the harvested dirty state.
    std::fs::write(repo.join("provider"), "committed\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "provider"]);
    let provider_sha = git_head(&repo, "HEAD");
    std::fs::write(repo.join("dirty"), "uncommitted\n").unwrap();
    git(&repo, &["add", "."]);
    let tree_sha = String::from_utf8(
        homeboy_test_support::git::GitFixture::new(&repo)
            .execute(&["write-tree"])
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let output = homeboy_test_support::git::GitFixture::new(&repo).execute(&[
        "commit-tree",
        &tree_sha,
        "-p",
        &provider_sha,
        "-m",
        "candidate",
    ]);
    assert!(output.status.success());
    let candidate_sha = String::from_utf8(output.stdout).unwrap().trim().to_string();
    git(
        &repo,
        &["update-ref", "refs/homeboy/candidates/test", &candidate_sha],
    );
    git(&repo, &["reset", "--hard", &base_sha]);
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = homeboy_core::observation::ObservationStore::open_initialized_in_roots(
        &context.path_roots(),
    )
    .unwrap();
    test(
        &repo,
        AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha,
            candidate_sha,
            tree_sha,
        },
        &store,
    );
}

fn request(repo: &Path, candidate: Option<AgentTaskCandidate>) -> AgentTaskPromotionRequest {
    let mut options = promotion_options(repo.to_str().unwrap());
    options.source = serde_json::to_string(&AgentTaskOutcome {
        task_id: "test".into(),
        status: AgentTaskOutcomeStatus::Succeeded,
        candidate,
        artifacts: Vec::new(),
        ..Default::default()
    })
    .unwrap();
    options.source_worktree_path = Some(repo.into());
    options.gates.verify = vec!["true".to_string()];
    options
}

#[test]
fn fresh_candidate_without_patch_promotes_provider_commits_and_dirty_state_as_one() {
    fixture(|repo, candidate, store| {
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let branch = git_head(repo, "HEAD");
        let mut checkpoint = None;
        let report = promote_with_provider_and_checkpoint_in_observation_store(
            request(repo, Some(candidate.clone())),
            &mut provider,
            &mut |report| {
                checkpoint = Some(report.clone());
                Ok(())
            },
            store,
        )
        .unwrap();
        assert_eq!(
            report.status,
            super::super::AgentTaskPromotionStatus::Applied
        );
        assert_eq!(
            report.candidate.as_ref().unwrap().candidate_sha,
            candidate.candidate_sha
        );
        assert_eq!(
            report
                .candidate
                .as_ref()
                .map(|candidate| candidate.tree_sha.as_str()),
            Some(candidate.tree_sha.as_str())
        );
        assert_eq!(report.changed_files, vec!["dirty", "provider"]);
        let diff = homeboy_test_support::git::GitFixture::new(repo).execute(&[
            "diff",
            "--name-only",
            &candidate.base_sha,
            &candidate.candidate_sha,
        ]);
        assert_eq!(
            report.changed_files.join("\n"),
            String::from_utf8(diff.stdout).unwrap().trim()
        );
        assert_eq!(git_head(repo, "HEAD"), branch);
        assert_eq!(git_head(repo, "HEAD"), candidate.base_sha);
        let branch = homeboy_test_support::git::GitFixture::new(repo).execute(&[
            "symbolic-ref",
            "--short",
            "HEAD",
        ]);
        assert_eq!(
            String::from_utf8(branch.stdout).unwrap().trim(),
            "destination"
        );
        assert_eq!(
            report.provenance["safety_baseline"]["tree"],
            git_head(repo, "HEAD^{tree}")
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("dirty")).unwrap(),
            "uncommitted\n"
        );
        assert!(provider.apply_calls.is_empty());
        assert!(checkpoint.is_some());
        assert_eq!(
            report.provenance["candidate_checkout"]["commit"],
            candidate.candidate_sha
        );
    });
}

#[test]
fn ignored_local_pr_head_is_preserved_and_aligned_but_unrelated_movement_is_refused() {
    fixture(|repo, candidate, store| {
        // Make the remote PR head and unpublished local head diverge.
        git(repo, &["checkout", "-b", "local", &candidate.base_sha]);
        std::fs::write(repo.join("local-only"), "unpublished\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "unpublished local"]);
        let local = git_head(repo, "HEAD");
        let remote = git_head(repo, &format!("{}^", candidate.candidate_sha));
        let mut candidate = candidate;
        candidate.base_sha = remote.clone();
        let mut options = request(repo, Some(candidate.clone()));
        options.source_run_id = Some("pr-head-test".into());
        let mut source: Value = serde_json::from_str(&options.source).unwrap();
        source["metadata"]["source_provenance"]["cook_pr_head_resolution"] = json!({
            "remote_head": remote, "local_head": local, "local_head_ignored": true,
        });
        options.source = source.to_string();
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };

        git(
            repo,
            &["commit", "--allow-empty", "-m", "unrelated movement"],
        );
        let unrelated = git_head(repo, "HEAD");
        let error = promote_with_provider_and_checkpoint_in_observation_store(
            options.clone(),
            &mut provider,
            &mut |_| panic!("must not checkpoint"),
            store,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("differs from the candidate base"));
        assert_eq!(git_head(repo, "HEAD"), unrelated);
        assert!(!repo.join("dirty").exists());

        git(repo, &["reset", "--hard", &local]);
        let expected =
            json!({"from": local, "to": remote, "ref": "refs/homeboy/superseded/pr-head-test"});
        let mut checkpointed = false;
        let report = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |report| {
                assert_eq!(report.provenance["destination_head_alignment"], expected);
                checkpointed = true;
                Ok(())
            },
            store,
        )
        .unwrap();
        assert!(checkpointed);
        assert_eq!(
            report.status,
            super::super::AgentTaskPromotionStatus::Applied
        );
        assert_eq!(report.provenance["destination_head_alignment"], expected);
        assert_eq!(git_head(repo, "HEAD"), remote);
        assert_eq!(
            git_head(repo, "refs/homeboy/superseded/pr-head-test"),
            local
        );
        assert!(!repo.join("local-only").exists());
        assert_eq!(
            std::fs::read_to_string(repo.join("dirty")).unwrap(),
            "uncommitted\n"
        );
    });
}

#[test]
fn gate_fix_on_a_moved_pr_head_promotes() {
    use crate::agent_task_scheduler::{
        AgentTaskExecutionContext, AgentTaskExecutorAdapter, AgentTaskPlan, AgentTaskScheduler,
    };

    struct EditCandidate(String);
    impl AgentTaskExecutorAdapter for EditCandidate {
        fn execute(
            &self,
            request: crate::agent_task::AgentTaskRequest,
            _: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            let root = Path::new(request.workspace.root.as_deref().unwrap());
            assert_eq!(git_head(root, "HEAD"), self.0);
            std::fs::write(root.join("dirty"), "uncommitted\n").unwrap();
            AgentTaskOutcome {
                task_id: request.task_id,
                status: AgentTaskOutcomeStatus::Succeeded,
                ..Default::default()
            }
        }
    }

    fixture(|repo, _, store| {
        let fork = git_head(repo, "HEAD");
        std::fs::write(repo.join("pr"), "rewritten PR work\n").unwrap();
        git(repo, &["add", "pr"]);
        git(repo, &["commit", "-m", "rewritten PR head"]);
        let pr_head = git_head(repo, "HEAD");
        let remote = tempfile::tempdir().unwrap();
        git(repo, &["init", "--bare", remote.path().to_str().unwrap()]);
        git(
            repo,
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        git(
            repo,
            &["push", "origin", "HEAD:main", "HEAD:refs/pull/42/head"],
        );
        git(repo, &["checkout", "-b", "launch", &fork]);
        git(repo, &["commit", "--allow-empty", "-m", "old PR head"]);
        let launch = git_head(repo, "HEAD");
        let task = serde_json::from_value(json!({
            "task_id": "test",
            "executor": { "backend": "test" },
            "instructions": "edit the PR",
            "workspace": {
                "root": repo,
                "task_url": "https://github.com/example/repo/pull/42",
            },
        }))
        .unwrap();
        let plan = AgentTaskPlan::new("test", vec![task]);
        crate::agent_task_lifecycle::submit_plan(&plan, Some("attempt-1")).unwrap();
        let aggregate =
            AgentTaskScheduler::new(std::sync::Arc::new(EditCandidate(pr_head.clone())))
                .with_run_id("attempt-1")
                .run(plan);
        let outcome = &aggregate.outcomes[0];
        let candidate = outcome
            .candidate
            .as_ref()
            .unwrap_or_else(|| panic!("expected a harvested PR candidate: {outcome:#?}"));
        assert_eq!(candidate.base_sha, pr_head);
        let mut first = request(repo, None);
        first.source_run_id = Some("attempt-1".into());
        first.source = serde_json::to_string(outcome).unwrap();
        let gate = "grep -qx corrected dirty";
        first.gates.verify = vec![gate.into()];
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            run_verify_command: true,
            ..Default::default()
        };
        let mut promote = |options| {
            promote_with_provider_and_checkpoint_in_observation_store(
                options,
                &mut provider,
                &mut |_| Ok(()),
                store,
            )
        };
        let failed = promote(first).unwrap();
        assert_eq!(
            failed.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        );
        assert_eq!(git_head(repo, "HEAD"), pr_head);

        let recipe = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-cook-recipe/v1",
            "cook_id": "test",
            "attempts": [],
            "promotion_transport": null,
            "gate_policy": null,
            "retry_budget": null,
            "finalization": { "task_base_sha": launch },
            "source_refs": [],
            "runtime_generation": "test",
            "sensitive_mappings": [],
            "harvest_context": {},
        }))
        .unwrap();
        let follow_up = serde_json::from_value(json!({
            "task_id": "test-gate-fix-2",
            "executor": { "backend": "test" },
            "instructions": "fix the gate",
            "inputs": { "cook_loop": { "gate_guided_candidate": failed.candidate } },
        }))
        .unwrap();
        crate::agent_task_service::cook_attempt_workspace::prepare_gate_guided_attempt_workspace(
            &recipe,
            &follow_up,
            repo,
            "attempt-2",
        )
        .unwrap();
        let repair = tempfile::tempdir().unwrap();
        let checkout = repair.path().join("repair");
        git(
            repo,
            &[
                "worktree",
                "add",
                "--detach",
                checkout.to_str().unwrap(),
                &candidate.candidate_sha,
            ],
        );
        std::fs::write(checkout.join("dirty"), "corrected\n").unwrap();
        let corrected_tree = crate::agent_task_candidate_tree::workspace_tree(&checkout).unwrap();
        let corrected = AgentTaskCandidate {
            candidate_sha: crate::agent_task_candidate_tree::commit_on(
                repo,
                &pr_head,
                &corrected_tree,
            )
            .unwrap(),
            tree_sha: corrected_tree,
            ..candidate.clone()
        };
        let mut second = request(repo, Some(corrected.clone()));
        second.source_run_id = Some("attempt-2".into());
        second.gates.verify = vec![gate.into()];
        let mut source: Value = serde_json::from_str(&second.source).unwrap();
        source["gate_feedback_baseline"] = json!(candidate);
        second.source = source.to_string();
        let promoted = promote(second).expect("gate fix promotes on the PR head");
        assert_eq!(promoted.status, AgentTaskPromotionStatus::Applied);
        assert_eq!(git_head(repo, "HEAD"), pr_head);
        assert_eq!(write_tree(repo), corrected.tree_sha);
    });
}

#[test]
fn moved_destination_is_a_typed_error_and_never_materializes() {
    fixture(|repo, candidate, store| {
        git(
            repo,
            &["commit", "--allow-empty", "-m", "destination moved"],
        );
        let head = git_head(repo, "HEAD");
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let error = promote_with_provider_and_checkpoint_in_observation_store(
            request(repo, Some(candidate)),
            &mut provider,
            &mut |_| panic!("must not checkpoint"),
            store,
        )
        .unwrap_err();
        assert!(std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<CandidateDestinationBaseMismatch>()
            .is_some());
        assert_eq!(git_head(repo, "HEAD"), head);
        assert!(!repo.join("dirty").exists());
    });
}

/// The attempt workspace shares the destination's branches. An attempt that
/// checks out the destination branch and commits there advances the
/// destination ref while its checkout stays on the base: promotion rewinds
/// that ref and lands the candidate, which carries those commits.
#[test]
fn a_destination_ref_the_candidate_advanced_is_rewound_and_promoted() {
    fixture(|repo, candidate, store| {
        let provider_commit = git_head(repo, &format!("{}^", candidate.candidate_sha));
        git(
            repo,
            &["update-ref", "refs/heads/destination", &provider_commit],
        );
        let mut options = request(repo, Some(candidate.clone()));
        options.source_run_id = Some("shared-ref".into());
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let report = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |_| Ok(()),
            store,
        )
        .unwrap();
        assert_eq!(report.status, AgentTaskPromotionStatus::Applied);
        assert_eq!(
            report.provenance["destination_head_alignment"],
            json!({"from": provider_commit, "to": candidate.base_sha, "ref": "refs/homeboy/superseded/shared-ref"})
        );
        assert_eq!(git_head(repo, "HEAD"), candidate.base_sha);
        assert_eq!(write_tree(repo), candidate.tree_sha);
    });
}

/// A retry builds its candidate from the Cook base, while the earlier
/// attempt's promotion committed that attempt's candidate at the destination
/// HEAD. The newer candidate supersedes it: after an incomplete verdict the
/// destination returns to the clean base; under gate feedback the earlier tree
/// stays staged on the base for the feedback layering.
#[test]
fn an_earlier_attempts_candidate_at_head_is_superseded_by_the_retry() {
    for feedback in [false, true] {
        fixture(|repo, candidate, store| {
            std::fs::write(repo.join("earlier"), "attempt 1\n").unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-m", "earlier attempt candidate"]);
            let earlier = git_head(repo, "HEAD");
            let earlier_tree = git_head(repo, "HEAD^{tree}");
            git(
                repo,
                &["update-ref", "refs/homeboy/candidates/attempt-1", &earlier],
            );
            let mut options = request(repo, Some(candidate.clone()));
            options.source_run_id = Some("attempt-2".into());
            if feedback {
                let mut source: Value = serde_json::from_str(&options.source).unwrap();
                source["gate_feedback_baseline"] = json!({
                    "base_sha": candidate.base_sha, "candidate_sha": earlier, "tree_sha": earlier_tree,
                });
                options.source = source.to_string();
            }
            let mut provider = FakePromotionWorkspaceProvider {
                workspace_path: Some(repo.into()),
                ..Default::default()
            };
            let report = promote_with_provider_and_checkpoint_in_observation_store(
                options,
                &mut provider,
                &mut |_| Ok(()),
                store,
            )
            .unwrap_or_else(|error| panic!("feedback={feedback}: {error}"));
            assert_eq!(
                report.status,
                super::super::AgentTaskPromotionStatus::Applied,
                "feedback={feedback}"
            );
            assert_eq!(
                report.provenance["destination_head_alignment"],
                json!({"from": earlier, "to": candidate.base_sha, "ref": "refs/homeboy/superseded/attempt-2"})
            );
            assert_eq!(git_head(repo, "refs/homeboy/superseded/attempt-2"), earlier);
            assert_eq!(
                std::fs::read_to_string(repo.join("dirty")).unwrap(),
                "uncommitted\n"
            );
        });
    }
}

#[test]
fn regate_reapplies_rebased_pr_candidate() {
    fixture(|repo, candidate, store| {
        // The published PR and the provider's rebased HEAD diverged. Harvest
        // retained both parents, with the published PR as the promotion base.
        let trunk = candidate.base_sha;
        std::fs::write(repo.join("old-pr-only"), "old PR contents\n").unwrap();
        git(repo, &["add", "old-pr-only"]);
        git(repo, &["commit", "-m", "published PR"]);
        let published = git_head(repo, "HEAD");
        let rebased = git_head(repo, &format!("{}^", candidate.candidate_sha));
        let candidate_sha = homeboy_core::git::run_git_trimmed(
            repo,
            &[
                "commit-tree",
                &candidate.tree_sha,
                "-p",
                &published,
                "-p",
                &rebased,
                "-m",
                "harvested rebase",
            ],
        )
        .unwrap();
        git(
            repo,
            &["update-ref", "refs/homeboy/candidates/test", &candidate_sha],
        );
        let candidate = AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: published.clone(),
            candidate_sha,
            tree_sha: candidate.tree_sha,
        };
        let mut options = request(repo, Some(candidate.clone()));
        options.source_run_id = Some("test".into());
        let mut source: Value = serde_json::from_str(&options.source).unwrap();
        source["metadata"]["candidate_harvest_shape"] = json!("rebased_head_merged");
        source["metadata"]["source_provenance"]["cook_pr_head_resolution"] = json!({
            "source": "fetched_remote_pr_head", "remote_head": published, "local_head": published,
        });
        options.source = source.to_string();
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        provider.run_verify_command = true;
        options.gates.verify = vec!["exit 1".into()];
        options.gates.repro = options.gates.verify.clone();
        let failed = promote_with_provider_and_checkpoint_in_observation_store(
            options.clone(),
            &mut provider,
            &mut |_| Ok(()),
            store,
        )
        .unwrap();
        assert!(failed.status.gate_failed());
        let checkpoint = serde_json::to_value(failed).unwrap();

        // A regate should run the replacement command on the restored tree,
        // not silently accept the old PR head or a previous gate verdict.
        git(repo, &["reset", "--hard", &published]);
        options.gates.verify = vec!["grep -qx uncommitted dirty && test ! -e old-pr-only".into()];
        let regate = || {
            super::super::resume_promoted_patch_replacement_gates_in_observation_store(
                options.clone(),
                repo,
                &checkpoint,
                store,
                || Ok(()),
            )
        };

        std::fs::write(repo.join("base"), "operator edit\n").unwrap();
        assert_eq!(
            regate().unwrap_err().details["kind"],
            "candidate_tree_mismatch"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("base")).unwrap(),
            "operator edit\n"
        );
        git(repo, &["reset", "--hard", &trunk]);
        assert_eq!(
            regate().unwrap_err().details["kind"],
            "candidate_tree_mismatch"
        );
        assert_eq!(git_head(repo, "HEAD"), trunk);
        git(repo, &["reset", "--hard", &published]);

        let regated = regate().expect("regate the harvested rebase from the published PR head");
        assert_eq!(regated.status, AgentTaskPromotionStatus::Applied);
        assert_eq!(regated.candidate, Some(candidate.clone()));
        assert_eq!(
            regated.deterministic_gates[0].status,
            crate::agent_task_gate::AgentTaskGateStatus::Succeeded
        );
        assert_eq!(git_head(repo, "HEAD"), published);
        assert_eq!(
            crate::agent_task_candidate_tree::workspace_tree(repo).unwrap(),
            candidate.tree_sha
        );
    });
}

/// #20458: two Cooks on one branch. A rework Cook fails its gate and ends
/// without publishing; its candidate ref keeps the work, so its finalization
/// restores the shared destination to the branch head. The earlier Cook's
/// recovery then regates its own candidate instead of refusing on the rework
/// Cook's leftovers, and a destination still holding them names that Cook.
#[test]
fn a_gate_failed_cooks_leftovers_do_not_block_another_cooks_recovery() {
    fixture(|repo, candidate, store| {
        let promote_failing = |options: &AgentTaskPromotionRequest| {
            let mut options = options.clone();
            options.gates.verify = vec!["exit 1".into()];
            let mut provider = FakePromotionWorkspaceProvider {
                workspace_path: Some(repo.into()),
                run_verify_command: true,
                ..Default::default()
            };
            let report = promote_with_provider_and_checkpoint_in_observation_store(
                options,
                &mut provider,
                &mut |_| Ok(()),
                store,
            )
            .unwrap();
            assert!(report.status.gate_failed(), "{report:#?}");
            serde_json::to_value(report).unwrap()
        };
        let git_output =
            |cwd: &Path, args: &[&str]| homeboy_core::git::run_git_trimmed(cwd, args).unwrap();
        let status = || git_output(repo, &["status", "--porcelain", "--untracked-files=all"]);

        // The earlier Cook (`test`) failed its gate; its checkpoint is what
        // recovery regates, and its own finalization restored the branch head.
        let mut earlier = request(repo, Some(candidate.clone()));
        earlier.source_run_id = Some("test".into());
        let checkpoint = promote_failing(&earlier);
        assert!(super::super::restore_unpublished_cook_destination(repo, "test").unwrap());
        assert_eq!(status(), "");

        // A rework Cook on the same branch stages its own candidate and fails.
        std::fs::write(repo.join("rework"), "rework\n").unwrap();
        git(repo, &["add", "rework"]);
        let rework_tree = git_output(repo, &["write-tree"]);
        let rework_sha = git_output(
            repo,
            &[
                "commit-tree",
                &rework_tree,
                "-p",
                &candidate.base_sha,
                "-m",
                "rework",
            ],
        );
        git(repo, &["reset", "--hard", &candidate.base_sha]);
        let mut rework = request(
            repo,
            Some(AgentTaskCandidate {
                excluded_dependency_paths: 0,
                base_sha: candidate.base_sha.clone(),
                candidate_sha: rework_sha,
                tree_sha: rework_tree,
            }),
        );
        rework.source_run_id = Some("cook-rework".into());
        git(
            repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/repo.git",
            ],
        );
        let mut rework_report = promote_failing(&rework);
        super::super::pin_applied_candidate("cook-rework", &mut rework_report, Some("rework"))
            .unwrap();
        assert_eq!(
            rework_report["candidate_ref"], "refs/homeboy/candidates/cook-rework",
            "{}",
            rework_report["candidate_ref_error"]
        );
        assert_ne!(status(), "");

        earlier.gates.verify = vec!["grep -qx uncommitted dirty && test ! -e rework".into()];
        let regate = || {
            super::super::resume_promoted_patch_replacement_gates_in_observation_store(
                earlier.clone(),
                repo,
                &checkpoint,
                store,
                || Ok(()),
            )
        };
        // While the leftovers remain, recovery names the Cook that left them.
        let refused = regate().unwrap_err();
        assert_eq!(refused.details["kind"], "candidate_tree_mismatch");
        assert_eq!(refused.details["left_by"]["cook_id"], "cook-rework");
        assert_eq!(
            refused.details["left_by"]["candidate_ref"],
            "refs/homeboy/candidates/cook-rework"
        );
        assert!(
            refused.message.contains("Cook cook-rework")
                && refused
                    .message
                    .contains("refs/homeboy/candidates/cook-rework"),
            "{}",
            refused.message
        );

        // The rework Cook ends without publishing: its worktree is restored
        // and its candidate ref keeps its work.
        assert!(super::super::restore_unpublished_cook_destination(repo, "cook-rework").unwrap());
        assert_eq!(status(), "");
        assert_eq!(git_head(repo, "HEAD"), candidate.base_sha);
        assert_eq!(
            git_head(repo, "refs/homeboy/candidates/cook-rework^{tree}"),
            rework_report["candidate"]["tree_sha"].as_str().unwrap()
        );

        let recovered = regate().expect("the earlier Cook's recovery succeeds");
        assert_eq!(recovered.status, AgentTaskPromotionStatus::Applied);
        assert_eq!(recovered.candidate, Some(candidate.clone()));
        assert_eq!(
            crate::agent_task_candidate_tree::workspace_tree(repo).unwrap(),
            candidate.tree_sha
        );
    });
}

/// Gate feedback onto a destination that never received the previous
/// candidate (clean at base) lays the new full candidate over the base.
#[test]
fn gate_feedback_onto_a_clean_base_destination_applies_the_new_candidate() {
    fixture(|repo, candidate, store| {
        std::fs::write(repo.join("earlier"), "attempt 1\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "earlier attempt candidate"]);
        let earlier = git_head(repo, "HEAD");
        let earlier_tree = git_head(repo, "HEAD^{tree}");
        git(repo, &["reset", "--hard", &candidate.base_sha]);
        let mut options = request(repo, Some(candidate.clone()));
        let mut source: Value = serde_json::from_str(&options.source).unwrap();
        source["gate_feedback_baseline"] = json!({
            "base_sha": candidate.base_sha, "candidate_sha": earlier, "tree_sha": earlier_tree,
        });
        options.source = source.to_string();
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let report = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |_| Ok(()),
            store,
        )
        .unwrap();
        assert_eq!(
            report.status,
            super::super::AgentTaskPromotionStatus::Applied
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("dirty")).unwrap(),
            "uncommitted\n"
        );
        assert!(!repo.join("earlier").exists());
    });
}

#[test]
fn gate_feedback_applies_after_a_failed_gate_restores_its_workspace() {
    for preexisting_user_file in [false, true] {
        fixture(|repo, candidate, store| {
            let mut provider = FakePromotionWorkspaceProvider {
                run_verify_command: true,
                workspace_path: Some(repo.into()),
                ..Default::default()
            };
            let mut first = request(repo, Some(candidate.clone()));
            first.gates.verify = vec![
            "printf 'gate output\\n' > base; rm provider; printf 'generated\\n' > gate-created; exit 1".into(),
        ];
            // This fixture needs a gate that rejects even when the base is red.
            first.gates.repro = first.gates.verify.clone();
            let failed = promote_with_provider_and_checkpoint_in_observation_store(
                first,
                &mut provider,
                &mut |_| Ok(()),
                store,
            )
            .unwrap();
            assert!(failed.status.gate_failed());
            assert_eq!(
                std::fs::read_to_string(repo.join("base")).unwrap(),
                "base\n"
            );
            assert_eq!(
                std::fs::read_to_string(repo.join("provider")).unwrap(),
                "committed\n"
            );
            assert!(!repo.join("gate-created").exists());
            if preexisting_user_file {
                std::fs::write(repo.join("user-file"), "user bytes\n").unwrap();
            } else {
                crate::agent_task_candidate_tree::validate_immutable_candidate_tree(
                    repo,
                    &candidate.candidate_sha,
                )
                .unwrap();
            }

            // Build the feedback candidate without disturbing the staged first attempt.
            let index = homeboy_core::git::private_index(repo).unwrap();
            let env = vec![("GIT_INDEX_FILE".into(), index.path().display().to_string())];
            homeboy_core::git::run_git_with_env(
                repo,
                &["read-tree", &candidate.tree_sha],
                "feedback tree",
                &env,
            )
            .unwrap();
            homeboy_core::git::run_git_with_env(
                repo,
                &["update-index", "--force-remove", "dirty"],
                "feedback edit",
                &env,
            )
            .unwrap();
            let tree =
                homeboy_core::git::run_git_with_env(repo, &["write-tree"], "feedback tree", &env)
                    .unwrap()
                    .trim()
                    .to_string();
            let sha = homeboy_core::git::run_git(
                repo,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &candidate.candidate_sha,
                    "-m",
                    "feedback",
                ],
                "feedback commit",
            )
            .unwrap()
            .trim()
            .to_string();
            let mut retry = request(
                repo,
                Some(AgentTaskCandidate {
                    excluded_dependency_paths: 0,
                    base_sha: candidate.base_sha.clone(),
                    candidate_sha: sha,
                    tree_sha: tree,
                }),
            );
            let mut source: Value = serde_json::from_str(&retry.source).unwrap();
            source["gate_feedback_baseline"] = json!(candidate);
            retry.source = source.to_string();
            let result = promote_with_provider_and_checkpoint_in_observation_store(
                retry,
                &mut provider,
                &mut |_| Ok(()),
                store,
            );
            if preexisting_user_file {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("candidate worktree differs"));
                assert_eq!(
                    std::fs::read_to_string(repo.join("user-file")).unwrap(),
                    "user bytes\n"
                );
            } else {
                assert_eq!(
                    result.unwrap().status,
                    super::super::AgentTaskPromotionStatus::Applied
                );
                assert!(!repo.join("dirty").exists());
            }
        });
    }
}

/// #20217: a passing gate that rewrites and stages tracked files must not
/// leave those writes in the destination a later Cook will reuse.
#[test]
fn passing_gate_writes_do_not_persist_in_the_destination() {
    fixture(|repo, candidate, store| {
        let mut provider = FakePromotionWorkspaceProvider {
            run_verify_command: true,
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let mut options = request(repo, Some(candidate.clone()));
        options.gates.verify = vec![
            "printf 'pin downgrade\\n' > base; printf 'lock\\n' > gate-created; git add base gate-created".into(),
        ];
        let report = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |_| Ok(()),
            store,
        )
        .unwrap();
        assert_eq!(
            report.status,
            super::super::AgentTaskPromotionStatus::Applied
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("base")).unwrap(),
            "base\n"
        );
        assert!(!repo.join("gate-created").exists());
        let index = homeboy_core::git::run_git(repo, &["write-tree"], "destination index")
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(index, candidate.tree_sha);
    });
}

#[test]
fn a_lab_only_gate_round_writes_no_controller_checkout() {
    traced_gate_round(false, |before_gate, full_trace| {
        assert!(!before_gate.is_empty());
        assert_eq!(
            full_trace.matches(" worktree add ").count(),
            0,
            "{full_trace}"
        );
        assert_eq!(full_trace.matches(" worktree remove ").count(), 0);
        assert_eq!(full_trace.matches(" worktree prune").count(), 0);
    });
}

#[test]
fn a_gate_that_moves_to_the_controller_gets_its_own_checkout() {
    traced_gate_round(true, |before_gate, full_trace| {
        assert_eq!(before_gate.matches(" worktree add ").count(), 0);
        assert_eq!(full_trace.matches(" worktree add ").count(), 1);
        assert_eq!(full_trace.matches(" worktree remove ").count(), 1);
    });
}

#[test]
fn a_gate_round_hashes_the_candidate_once_before_the_first_gate() {
    traced_gate_round(false, |before_gate, _| {
        assert_eq!(before_gate.matches(" add -A").count(), 1, "{before_gate}");
        assert_eq!(
            before_gate.matches(" add --all").count(),
            0,
            "{before_gate}"
        );
    });
}

fn traced_gate_round(move_local: bool, check: impl FnOnce(&str, &str)) {
    use crate::agent_task_gate::placement::{
        active_transport, register_lab_gate_transport, LabGateReceipt, LabGateRequest,
        LabGateTransport,
    };
    use crate::agent_task_gate::GateSupervision;
    use homeboy_control_plane_contract::ControlPlaneGatePlacement;
    use std::sync::{Arc, OnceLock};

    struct Transport {
        trace: PathBuf,
        handed_out: Arc<OnceLock<String>>,
        move_local: bool,
        candidate: AgentTaskCandidate,
    }
    impl LabGateTransport for Transport {
        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            _: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            let _ = self
                .handed_out
                .set(std::fs::read_to_string(&self.trace).unwrap());
            let Value::Object(candidate) = serde_json::to_value(&request.candidate).unwrap() else {
                panic!("missing Lab candidate")
            };
            assert_eq!(
                candidate["fingerprint"]["head"],
                self.candidate.candidate_sha
            );
            assert_eq!(candidate["fingerprint"]["tree"], self.candidate.tree_sha);
            assert_eq!(git_head(cwd, "HEAD"), self.candidate.base_sha);
            let mut error =
                Error::invalid_argument("runner", "fixture did not start a remote command")
                    .with_retryable(false);
            if self.move_local {
                error.details[crate::agent_task_gate::GATE_REPLACED_DETAIL] = json!(true);
            }
            Err(error)
        }
    }

    fixture(|repo, candidate, store| {
        let trace = tempfile::NamedTempFile::new().unwrap();
        let handed_out = Arc::new(OnceLock::new());
        let previous = active_transport();
        register_lab_gate_transport(Arc::new(Transport {
            trace: trace.path().into(),
            handed_out: handed_out.clone(),
            move_local,
            candidate: candidate.clone(),
        }));
        let mut options = request(repo, Some(candidate.clone()));
        options.gates.hydrate_dependencies = false;
        options.gates.gate_environment.lab_runner = Some("trace-fixture-lab".into());
        options.gates.verify = vec![format!(
            "test \"$(git rev-parse HEAD)\" = {} && touch local-gate-output",
            candidate.candidate_sha
        )];
        let placed = handed_out.clone();
        let supervision = GateSupervision {
            timeout: std::time::Duration::from_secs(30),
            no_progress_timeout: std::time::Duration::from_secs(30),
            heartbeat_interval: std::time::Duration::from_secs(1),
            on_spawn: Arc::new(|_, _| Ok(())),
            on_heartbeat: Arc::new(|_| Ok(())),
            is_cancelled: Arc::new(|| false),
            placement_override: Arc::new(move || {
                (move_local && placed.get().is_some()).then_some(ControlPlaneGatePlacement::Local)
            }),
        };
        let _trace = homeboy_core::test_support::EnvVarGuard::set("GIT_TRACE", trace.path());
        let result = super::super::promote::with_gate_supervision(supervision, || {
            super::super::promote::promote_with_checkpoint_in_observation_store(
                options,
                store,
                None,
                |_| Ok(()),
            )
        });
        register_lab_gate_transport(previous);
        let report = result.unwrap();
        assert_eq!(
            report.provenance["candidate_checkout"]["commit"],
            candidate.candidate_sha
        );
        assert_eq!(
            report.provenance["candidate_checkout"]["tree"],
            candidate.tree_sha
        );
        let gate = &report.deterministic_gates[0];
        if move_local {
            assert_eq!(report.status, AgentTaskPromotionStatus::Applied, "{gate:?}");
            assert_ne!(
                gate.cwd.as_ref().unwrap().effective,
                repo.display().to_string()
            );
        } else {
            assert_eq!(
                report.status,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
            );
        }
        assert!(!repo.join("local-gate-output").exists());
        assert_eq!(git_head(repo, "HEAD"), candidate.base_sha);
        assert_eq!(
            git_head(repo, ":dirty"),
            git_head(repo, &format!("{}:dirty", candidate.candidate_sha))
        );
        // Ignore admission commands before the destination's actual apply.
        let start = |trace: &str| {
            trace
                .lines()
                .position(|line| line.contains(" read-tree -u -m HEAD "))
                .expect("candidate apply in Git trace")
        };
        let after_apply = |trace: &str| {
            trace
                .lines()
                .skip(start(trace) + 1)
                .collect::<Vec<_>>()
                .join("\n")
        };
        check(
            &after_apply(handed_out.get().expect("Lab dispatch")),
            &after_apply(&std::fs::read_to_string(trace.path()).unwrap()),
        );
    });
}

#[test]
fn recorded_tree_mismatch_is_a_typed_error_before_destination_mutation() {
    fixture(|repo, mut candidate, store| {
        candidate.tree_sha = git_head(repo, "HEAD^{tree}");
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let error = promote_with_provider_and_checkpoint_in_observation_store(
            request(repo, Some(candidate)),
            &mut provider,
            &mut |_| panic!("must not checkpoint"),
            store,
        )
        .unwrap_err();
        assert!(std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<CandidateTreeMismatch>()
            .is_some());
        assert!(!repo.join("dirty").exists());
    });
}

#[test]
fn no_candidate_and_no_change_never_runs_gates() {
    fixture(|repo, _, store| {
        let mut options = request(repo, None);
        let mut source: serde_json::Value = serde_json::from_str(&options.source).unwrap();
        source["status"] = json!("no_op");
        options.source = source.to_string();
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let report = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |_| panic!("no change must not checkpoint"),
            store,
        )
        .unwrap();
        assert_eq!(
            report.status,
            super::super::AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges)
        );
        assert!(report.changed_files.is_empty());
        assert!(provider.verify_calls.is_empty());
        assert!(provider.apply_calls.is_empty());
    });
}

#[test]
fn patch_only_records_are_explicitly_non_recoverable() {
    fixture(|repo, _, store| {
        let mut options = request(repo, None);
        let mut source: serde_json::Value = serde_json::from_str(&options.source).unwrap();
        source["artifacts"] = json!([{"schema": AGENT_TASK_ARTIFACT_SCHEMA, "id": "patch", "kind": "patch", "path": "missing.patch"}]);
        options.source = source.to_string();
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let error = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |_| panic!("must not checkpoint"),
            store,
        )
        .unwrap_err();
        assert!(error.message.contains("non-recoverable"));
        assert_eq!(error.retryable, Some(false));
    });
}

fn write_tree(repo: &Path) -> String {
    let output = homeboy_test_support::git::GitFixture::new(repo).execute(&["write-tree"]);
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// #18888: a superseded attempt's promotion left its candidate staged on the
/// Cook base. The newer gated candidate promotes without a manual reset, and
/// the superseded tree stays reachable through a ref.
#[test]
fn a_superseded_attempts_staged_candidate_is_snapshotted_and_released() {
    fixture(|repo, candidate, store| {
        std::fs::write(repo.join("earlier"), "attempt 1\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "earlier attempt candidate"]);
        let earlier = git_head(repo, "HEAD");
        let earlier_tree = git_head(repo, "HEAD^{tree}");
        git(
            repo,
            &["update-ref", "refs/homeboy/candidates/attempt-1", &earlier],
        );
        // The shape a promotion leaves: HEAD on the base, candidate staged.
        git(repo, &["reset", "--soft", &candidate.base_sha]);
        assert_eq!(write_tree(repo), earlier_tree);
        let mut options = request(repo, Some(candidate.clone()));
        options.source_run_id = Some("attempt-2".into());
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let report = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |_| Ok(()),
            store,
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            report.status,
            super::super::AgentTaskPromotionStatus::Applied
        );
        let reference = "refs/homeboy/superseded-worktree/attempt-2";
        assert_eq!(report.provenance["destination_residue"]["ref"], reference);
        assert_eq!(
            report.provenance["destination_residue"]["attributed_to"],
            "refs/homeboy/candidates/attempt-1"
        );
        assert_eq!(
            git_head(repo, &format!("{reference}^{{tree}}")),
            earlier_tree
        );
        assert_eq!(git_head(repo, "HEAD"), candidate.base_sha);
        assert_eq!(write_tree(repo), candidate.tree_sha);
        assert!(!repo.join("earlier").exists());
        assert_eq!(
            std::fs::read_to_string(repo.join("dirty")).unwrap(),
            "uncommitted\n"
        );
    });
}

/// Edits Homeboy cannot attribute to its own candidates still stop promotion,
/// untouched, and the refusal names the snapshot that preserves them.
#[test]
fn unattributed_destination_edits_refuse_promotion_and_name_the_snapshot() {
    fixture(|repo, candidate, store| {
        std::fs::write(repo.join("user.txt"), "keep me\n").unwrap();
        let mut options = request(repo, Some(candidate.clone()));
        options.source_run_id = Some("attempt-2".into());
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.into()),
            ..Default::default()
        };
        let error = promote_with_provider_and_checkpoint_in_observation_store(
            options,
            &mut provider,
            &mut |_| panic!("must not checkpoint"),
            store,
        )
        .unwrap_err();
        let reference = "refs/homeboy/superseded-worktree/attempt-2";
        assert!(error.message.contains("must be clean"), "{error}");
        assert!(error.message.contains(reference), "{error}");
        assert_eq!(error.details["destination_snapshot_ref"], reference);
        assert_eq!(error.details["promotion_pre_apply_refusal"], true);
        assert_eq!(
            std::fs::read_to_string(repo.join("user.txt")).unwrap(),
            "keep me\n"
        );
        let shown = homeboy_test_support::git::GitFixture::new(repo)
            .execute(&["show", &format!("{reference}:user.txt")]);
        assert_eq!(shown.stdout, b"keep me\n");
        assert_eq!(git_head(repo, "HEAD"), candidate.base_sha);
        assert!(!repo.join("dirty").exists());
    });
}
