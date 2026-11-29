//! Split partition of tests (see mod.rs for shared setup).
#![cfg(test)]

use super::super::promote::normalize_fixture_diff;
use super::super::types::{AgentTaskPromotionRequest, AgentTaskPromotionStatus};
use super::candidate_fixture::{promote_with_provider, promote_with_provider_in_observation_store};
use super::*;
use crate::agent_task::{AGENT_TASK_ARTIFACT_SCHEMA, AGENT_TASK_OUTCOME_SCHEMA};
use crate::agent_task_gate::{AgentTaskGateRevealPolicy, VerifyGateOptions};
use homeboy_core::cook_status::GateVerdict;
use serde_json::Value;
use std::path::Path;

#[test]
fn promotion_uses_verified_controller_projection_for_recovered_runner_aggregate_sources() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let observation_store =
            homeboy_core::observation::ObservationStore::open_initialized().expect("store");
        let run_id = "recovered-lab-run";
        let task_id = "implement";
        let artifact_id = "patch";
        let projected_path =
            record_controller_projection(run_id, task_id, artifact_id, VALID_PATCH);
        let source = recovered_runner_aggregate(
            task_id,
            artifact_id,
            &sha256_hex(VALID_PATCH),
            VALID_PATCH.len(),
        );

        for aggregate_file_source in [false, true] {
            let aggregate_file = tempfile::NamedTempFile::new().expect("aggregate source");
            std::fs::write(aggregate_file.path(), &source).expect("write aggregate source");
            let source_path = aggregate_file_source.then(|| aggregate_file.path().to_path_buf());
            let temp = tempfile::tempdir().expect("promotion tempdir");
            let mut provider = FakePromotionWorkspaceProvider {
                workspace_path: Some(temp.path().join("target")),
                ..Default::default()
            };

            let report = promote_with_provider_in_observation_store(
                AgentTaskPromotionRequest {
                    source: source.clone(),
                    source_run_id: Some(run_id.to_string()),
                    source_path,
                    source_worktree_path: None,
                    base_ref: None,
                    task_base_sha: None,
                    candidate_ref: None,
                    to_worktree: "homeboy@recovered-promotion".to_string(),
                    task_id: Some(task_id.to_string()),
                    artifact_id: Some(artifact_id.to_string()),
                    dry_run: false,
                    gates: VerifyGateOptions::default(),
                    provider_invocation: None,
                    repository_integrity_evidence: None,
                },
                &mut provider,
                &observation_store,
            )
            .expect("recovered aggregate promotes from controller projection");

            assert!(projected_path.is_file());
            assert!(report.candidate.is_some());
        }
    });
}

// A reused destination branch's earlier commits are not changes from this attempt.
#[test]
fn unchanged_attempt_on_a_reused_branch_skips_gates() {
    let _home = gate_home();
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).expect("create repo");
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "homeboy@example.test"]);
    git(&repo, &["config", "user.name", "Homeboy Test"]);
    git(&repo, &["checkout", "-b", "main"]);
    std::fs::write(repo.join("lib.rs"), "base\n").expect("write base");
    git(&repo, &["add", "lib.rs"]);
    git(&repo, &["commit", "-m", "base"]);
    git(
        &repo,
        &["remote", "add", "origin", repo.to_str().expect("repo path")],
    );
    // A reused issue branch already carries an earlier wave's commit.
    git(&repo, &["checkout", "-b", "fix/issue"]);
    std::fs::write(repo.join("lib.rs"), "earlier wave\n").expect("write prior commit");
    git(&repo, &["commit", "-am", "earlier wave"]);
    let revision = git_head(&repo, "HEAD");
    let (source_path, source) = write_empty_patch_source(&temp);
    for verified in [false, true] {
        let mut outcome: Value = serde_json::from_str(&source).expect("parse source");
        if verified {
            outcome["metadata"] = serde_json::json!({
                crate::agent_task::HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY: true,
            });
        }
        let outcome = outcome.to_string();
        std::fs::write(&source_path, &outcome).expect("write unchanged outcome");
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.clone()),
            ..Default::default()
        };

        let report = promote_with_provider(
            AgentTaskPromotionRequest {
                source: outcome,
                source_run_id: Some(format!("run-unchanged-{verified}")),
                source_path: Some(source_path.clone()),
                source_worktree_path: Some(repo.clone()),
                base_ref: Some("main".to_string()),
                task_base_sha: Some(revision.clone()),
                candidate_ref: None,
                to_worktree: "repo@issue".to_string(),
                task_id: None,
                artifact_id: None,
                dry_run: false,
                gates: VerifyGateOptions {
                    verify: vec!["public-check".to_string()],
                    ..Default::default()
                },
                provider_invocation: None,
                repository_integrity_evidence: None,
            },
            &mut provider,
        )
        .unwrap_or_else(|error| panic!("verified={verified}: {error}"));

        assert_eq!(
            report.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::NoChanges)
        );
        assert!(
            report.changed_files.is_empty(),
            "{:?}",
            report.changed_files
        );
        assert!(report.deterministic_gates.is_empty());
        assert!(provider.verify_calls.is_empty(), "no gate may run");
        assert!(provider.apply_calls.is_empty());
        assert_eq!(report.target.head.as_deref(), Some(revision.as_str()));
    }
}

#[test]
fn committed_changes_retain_a_controller_baseline_before_source_cleanup() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let observation_store =
            homeboy_core::observation::ObservationStore::open_initialized().expect("store");
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).expect("create repo");
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["config", "user.email", "homeboy@example.test"]);
        git(&repo, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(repo.join("lib.rs"), "old\n").expect("base");
        git(&repo, &["add", "lib.rs"]);
        git(&repo, &["commit", "-m", "base"]);
        let base = git_head(&repo, "HEAD");
        std::fs::write(repo.join("lib.rs"), "new\n").expect("candidate");
        git(&repo, &["commit", "-am", "candidate"]);
        let (source_path, source) = write_empty_patch_source(&temp);
        record_controller_projection("baseline-run", "other-task", "other", VALID_PATCH);
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.clone()),
            ..Default::default()
        };

        let report = promote_with_provider_in_observation_store(
            AgentTaskPromotionRequest {
                source,
                source_run_id: Some("baseline-run".to_string()),
                source_path: Some(source_path),
                source_worktree_path: Some(repo),
                base_ref: None,
                task_base_sha: Some(base),
                candidate_ref: Some(git_head(provider.workspace_path.as_ref().unwrap(), "HEAD")),
                to_worktree: "repo@committed-follow-up".to_string(),
                task_id: None,
                artifact_id: None,
                dry_run: false,
                gates: VerifyGateOptions::default(),
                provider_invocation: None,
                repository_integrity_evidence: None,
            },
            &mut provider,
            &observation_store,
        )
        .expect("committed changes promote");
        let original_path = temp.path().join(format!(
            "committed-changes-{}.patch",
            report.candidate.as_ref().unwrap().tree_sha
        ));
        assert!(
            !original_path.exists(),
            "adoption must not create a patch carrier"
        );
        assert!(report.candidate.is_some());
        let candidate: crate::agent_task::AgentTaskCandidate =
            serde_json::from_value(report.provenance["candidate_commit"].clone()).unwrap();
        super::super::promote::validate_candidate_commit(
            provider.workspace_path.as_deref().unwrap(),
            &candidate,
        )
        .expect("candidate survives without patch evidence");
        assert!(
            crate::agent_task_lifecycle::verified_controller_artifact_projection_path_in_store(
                &observation_store,
                "baseline-run",
                "forged-task",
                &crate::agent_task::AgentTaskArtifact {
                    id: "forged".into(),
                    kind: "patch".into(),
                    sha256: Some(sha256_hex(VALID_PATCH)),
                    ..Default::default()
                },
            )
            .expect("forged lookup")
            .is_none()
        );
    });
}

#[test]
fn promote_dry_run_validates_provider_request_without_applying() {
    let _home = gate_home();
    let temp = tempfile::tempdir().expect("tempdir");
    let (source_path, source) = write_patch_source(&temp);

    let mut provider = FakePromotionWorkspaceProvider {
        workspace_path: Some(temp.path().join("controlled-worktree")),
        ..Default::default()
    };
    let report = promote_with_provider(
        AgentTaskPromotionRequest {
            source,
            source_run_id: None,
            source_path: Some(source_path),
            source_worktree_path: None,
            base_ref: None,
            task_base_sha: None,
            candidate_ref: None,
            to_worktree: "repo@promoted-task".to_string(),
            task_id: None,
            artifact_id: None,
            dry_run: true,
            gates: VerifyGateOptions {
                verify: Vec::new(),
                private_verify: Vec::new(),
                private_gate_reveal: AgentTaskGateRevealPolicy::FullEvidence,
                ..Default::default()
            },
            provider_invocation: None,
            repository_integrity_evidence: None,
        },
        &mut provider,
    )
    .expect("dry-run promotion report");

    assert_eq!(report.status, AgentTaskPromotionStatus::DryRun);
    assert_eq!(report.source.task_id, "task-1");
    assert!(report.candidate.is_some());
    assert_eq!(report.changed_files, vec!["src/lib.rs"]);
    assert!(provider.apply_calls.is_empty());
    assert!(report.command_evidence.is_empty());
    assert!(report.deterministic_gates.is_empty());
}

#[test]
fn promote_verification_failure_keeps_the_applied_target_recoverable() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("tempdir");
        let worktree_path = temp.path().join("fresh-managed-target");
        std::fs::create_dir(&worktree_path).expect("create target");
        git(&worktree_path, &["init"]);
        let (source_path, source) = write_patch_source(&temp);
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(worktree_path.clone()),
            verify_exit_code: 1,
            ..Default::default()
        };

        let report = promote_with_provider(
            AgentTaskPromotionRequest {
                source,
                source_run_id: Some("runner-only-run".to_string()),
                source_path: Some(source_path),
                source_worktree_path: None,
                base_ref: None,
                task_base_sha: None,
                candidate_ref: None,
                to_worktree: "homeboy@fix-7964".to_string(),
                task_id: None,
                artifact_id: None,
                dry_run: false,
                gates: VerifyGateOptions {
                    verify: vec!["false".to_string()],
                    private_verify: Vec::new(),
                    private_gate_reveal: AgentTaskGateRevealPolicy::FullEvidence,
                    ..Default::default()
                },
                provider_invocation: None,
                repository_integrity_evidence: None,
            },
            &mut provider,
        )
        .expect("verification failure is a recoverable promotion report");

        assert_eq!(
            report.status,
            AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
        );
        assert!(report.status.patch_promoted());
        assert_eq!(report.target.path.as_deref(), worktree_path.to_str());
        assert!(provider.apply_calls.is_empty());
        assert_eq!(provider.verify_calls.len(), 1);
        assert_eq!(report.operator_notification.status, "blocked");
    });
}

#[test]
fn promote_applies_normalized_lab_sandbox_patch_with_fake_workspace_provider() {
    let _home = gate_home();
    let temp = tempfile::tempdir().expect("tempdir");
    let patch = "diff --git a/workspace/homeboy-refactor-command-contract-boundaries-abc/src/lib.rs b/workspace/homeboy-refactor-command-contract-boundaries-abc/src/lib.rs\n--- a/workspace/homeboy-refactor-command-contract-boundaries-abc/src/lib.rs\n+++ b/workspace/homeboy-refactor-command-contract-boundaries-abc/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";
    let patch_path = temp.path().join("changes.patch");
    std::fs::write(&patch_path, patch).expect("write patch");
    let source_path = temp.path().join("outcome.json");
    let source = serde_json::json!({
        "schema": AGENT_TASK_OUTCOME_SCHEMA,
        "task_id": "task-1",
        "status": "succeeded",
        "artifacts": [{
            "schema": AGENT_TASK_ARTIFACT_SCHEMA,
            "id": "patch",
            "kind": "patch",
            "path": "changes.patch",
            "size_bytes": patch.len(),
            "sha256": sha256_hex(patch)
        }]
    })
    .to_string();
    std::fs::write(&source_path, &source).expect("write source");
    let mut provider = FakePromotionWorkspaceProvider {
        workspace_path: Some(temp.path().join("worktree")),
        ..Default::default()
    };

    let report = promote_with_provider(
        AgentTaskPromotionRequest {
            source,
            source_run_id: None,
            source_path: Some(source_path),
            source_worktree_path: None,
            base_ref: None,
            task_base_sha: None,
            candidate_ref: None,
            to_worktree: "homeboy@promoted-task".to_string(),
            task_id: None,
            artifact_id: None,
            dry_run: false,
            gates: VerifyGateOptions {
                verify: Vec::new(),
                private_verify: Vec::new(),
                private_gate_reveal: AgentTaskGateRevealPolicy::SummaryOnly,
                ..Default::default()
            },
            provider_invocation: None,
            repository_integrity_evidence: None,
        },
        &mut provider,
    )
    .expect("promote applies normalized patch");

    assert_eq!(report.changed_files, vec!["src/lib.rs"]);
    assert!(provider.apply_calls.is_empty());
    let normalized = normalize_fixture_diff(patch, "homeboy@promoted-task").unwrap();
    assert!(normalized
        .content
        .contains("diff --git a/src/lib.rs b/src/lib.rs"));
    assert!(!normalized
        .content
        .contains("workspace/homeboy-refactor-command-contract-boundaries"));
}

#[test]
fn explicit_candidate_rejections_leave_target_unmodified() {
    let (temp, repo, base, candidate) = adopted_commit_repo();
    let cases = [
        (
            "unresolved",
            "not-a-commit".to_string(),
            base.clone(),
            "not present",
        ),
        (
            "stale",
            candidate.clone(),
            "0000000000000000000000000000000000000000".to_string(),
            "git rev-parse",
        ),
    ];
    for (name, candidate_ref, task_base, expected) in cases {
        let mut provider = FakePromotionWorkspaceProvider {
            workspace_path: Some(repo.clone()),
            ..Default::default()
        };
        let error = promote_with_provider(
            adopted_commit_options(
                &temp,
                &repo,
                task_base,
                candidate_ref,
                VerifyGateOptions::default(),
            ),
            &mut provider,
        )
        .expect_err(name);
        assert!(
            error.message.contains(expected),
            "{name}: {}",
            error.message
        );
        assert!(provider.apply_calls.is_empty(), "{name} mutated target");
    }
}

/// Harvest captures `git diff --binary --full-index --find-renames`; sections
/// for binary edits, pure renames, empty files and mode changes carry only a
/// `diff --git` header, and each must still name its changed files (#16005).
#[test]
fn normalize_fixture_diff_reads_changed_files_from_header_only_sections() {
    type Change = fn(&Path);
    let cases: [(&str, Change, &[&str]); 5] = [
        (
            "binary edit",
            |repo| std::fs::write(repo.join("image.bin"), [0u8, 1, 2, 255, 0, 9]).unwrap(),
            &["image.bin"],
        ),
        (
            "rename",
            |repo| git(repo, &["mv", "notes.txt", "renamed.txt"]),
            &["notes.txt", "renamed.txt"],
        ),
        (
            "empty file",
            |repo| std::fs::write(repo.join("empty.txt"), "").unwrap(),
            &["empty.txt"],
        ),
        (
            "mode change",
            |repo| {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    repo.join("notes.txt"),
                    std::fs::Permissions::from_mode(0o755),
                )
                .unwrap()
            },
            &["notes.txt"],
        ),
        (
            "text edit",
            |repo| std::fs::write(repo.join("notes.txt"), "changed\n").unwrap(),
            &["notes.txt"],
        ),
    ];
    for (name, change, expected) in cases {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path();
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.email", "homeboy@example.test"]);
        git(repo, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(repo.join("notes.txt"), "original\n").unwrap();
        std::fs::write(repo.join("image.bin"), [0u8, 1, 2, 3, 0, 5]).unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "base"]);
        change(repo);
        git(repo, &["add", "-A"]);
        let output = Command::new("git")
            .current_dir(repo)
            .args([
                "diff",
                "--cached",
                "--binary",
                "--full-index",
                "--find-renames",
                "HEAD",
            ])
            .output()
            .expect("git diff");
        let patch = String::from_utf8(output.stdout).expect("utf8 patch");
        assert!(patch.starts_with("diff --git "), "{name} produced a patch");

        let normalized = normalize_fixture_diff(&patch, "homeboy@promoted-task")
            .unwrap_or_else(|error| panic!("{name} normalizes: {error:?}"));
        assert_eq!(normalized.changed_files, expected, "{name}");
    }
}
