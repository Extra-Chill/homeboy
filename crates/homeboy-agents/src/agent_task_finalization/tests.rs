#![cfg(test)]

use super::*;
use crate::{
    agent_task::{
        AgentTaskArtifact, AgentTaskOutcome, AgentTaskOutcomeStatus, AgentTaskRequest,
        AGENT_TASK_ARTIFACT_SCHEMA,
    },
    agent_task_scheduler::{
        AgentTaskAggregate, AgentTaskAggregateTotals, AgentTaskPlan, AgentTaskProgressEvent,
        AgentTaskQueueStatus, AGENT_TASK_AGGREGATE_SCHEMA,
    },
};
use homeboy_control_plane_contract::ControlPlaneState;
use homeboy_core::run_lifecycle_record::{
    ExternalRuntimeId, ProviderRuntimeLifecycle, ProviderRuntimeState, RunExecutionLifecycle,
};
use homeboy_lifecycle_contract::RunExecutionState;

/// Finalization reads `options.run_id`'s durable lifecycle record from the
/// ambient store. Without its own isolated home a test resolves that store
/// through whichever parallel test holds the process-wide home override, and
/// reads it while that test creates or deletes it ("no such table: runs",
/// #14832). Mock-backend tests therefore finalize in their own isolated home;
/// tests that seed durable records isolate once and call
/// `super::finalize_pr_with_backend` directly.
fn finalize_pr_with_backend<B: AgentTaskPrFinalizationBackend>(
    options: AgentTaskPrFinalizationOptions,
    backend: &mut B,
) -> Result<AgentTaskPrFinalizationReport> {
    homeboy_core::test_support::with_isolated_home(|_| {
        super::finalize_pr_with_backend(options, backend, &ambient_store()?)
    })
}

/// [`finalize_pr_with_backend`]'s isolation for the preflight entry point.
fn preflight_pr_with_backend<B: AgentTaskPrFinalizationBackend>(
    options: AgentTaskPrFinalizationOptions,
    backend: &mut B,
) -> Result<AgentTaskPrFinalizationReport> {
    homeboy_core::test_support::with_isolated_home(|_| {
        super::preflight_pr_with_backend(options, backend, &ambient_store()?)
    })
}

fn ambient_store() -> Result<crate::agent_task_lifecycle::AgentTaskLifecycleStore> {
    crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
}

#[derive(Default)]
pub(super) struct MockBackend {
    pub(super) branch: String,
    changed_files: Vec<String>,
    added_paths: Vec<String>,
    resolved_base: Option<AgentTaskPrResolvedBase>,
    publication_base_sha: Option<String>,
    /// The live tip of the publication head branch on its remote.
    publication_head_sha: Option<String>,
    publication_base_behind_by: Option<u64>,
    candidate_base_sha: Option<String>,
    pr_lookup_complete: bool,
    publication_observed_after_pr_lookup: bool,
    pub(super) existing_pr: Option<AgentTaskPrRef>,
    existing_title: Option<String>,
    existing_body: Option<String>,
    last_title: Option<String>,
    merged_pr: Option<AgentTaskPrRef>,
    merged_pr_head_sha: Option<String>,
    create_error: bool,
    /// A PR a concurrent publication opens between our lookup and create:
    /// `create_pr` reports GitHub's conflict and the PR becomes findable.
    concurrent_pr: Option<AgentTaskPrRef>,
    push_error: bool,
    /// A remote whose push reports success but whose branch keeps this SHA.
    remote_ref_unchanged: Option<String>,
    identity_error: bool,
    hydrate_error: bool,
    hydrate_run_id: Option<String>,
    pub(super) lifecycle: Option<AgentTaskPrDurableRun>,
    pub(super) gate_proof: Option<AgentTaskPrDurableGateProof>,
    committed: bool,
    pushed: bool,
    pub(super) created: bool,
    created_draft: bool,
    pub(super) create_calls: u8,
    commit_calls: u8,
    push_calls: u8,
    pushed_commit_sha: Option<String>,
    updated: bool,
    last_body: String,
    publication_binding: Option<AgentTaskPublicationBinding>,
    publication_binding_calls: u8,
    binding_io_failures: u8,
    component_ids: Vec<Option<String>>,
    /// Classify the candidate against the real worktree, so a
    /// test observes exactly what finalization would do to the destination.
    pub(super) real_git: bool,
    pub(super) read_failure: bool,
    /// The verdict on a moved publication target, without real Git.
    target_move: Option<TargetMove>,
    /// With real Git: the gates a re-verification reports instead of
    /// running the recorded contract.
    pub(super) reverified_gates: Option<Vec<HomeboyGateResult>>,
    pub(super) reconcile_calls: u8,
    /// Ordered push, PR-head read-back, and ready transitions.
    publication_events: Vec<String>,
}

impl MockBackend {
    pub(super) fn body(&self) -> &str {
        &self.last_body
    }
}

impl AgentTaskPrFinalizationBackend for MockBackend {
    fn added_candidate_paths(
        &mut self,
        _path: &str,
        _base: &str,
        _tree: &str,
    ) -> Result<Vec<String>> {
        Ok(self.added_paths.clone())
    }
    fn prepare_manual_candidate(
        &mut self,
        _path: &str,
        base: &str,
    ) -> Result<(crate::agent_task::AgentTaskCandidate, Vec<String>)> {
        if self.real_git {
            return RealAgentTaskPrFinalizationBackend.prepare_manual_candidate(_path, base);
        }
        Ok((
            crate::agent_task::AgentTaskCandidate {
                base_sha: base.into(),
                candidate_sha: "candidate-sha".into(),
                tree_sha: "candidate-tree".into(),
            },
            self.changed_files.clone(),
        ))
    }
    fn candidate_dates(&mut self, _path: &str, _candidate_sha: &str) -> Result<(String, String)> {
        if self.real_git {
            return RealAgentTaskPrFinalizationBackend.candidate_dates(_path, _candidate_sha);
        }
        Ok(("2026-01-01T00:00:00Z".into(), "2026-01-01T00:00:00Z".into()))
    }
    fn publish_tree(
        &mut self,
        _path: &str,
        _candidate: &crate::agent_task::AgentTaskCandidate,
        _parent: &str,
        _head: Option<&str>,
        _message: &str,
        _dates: &(String, String),
    ) -> Result<String> {
        if self.real_git {
            return RealAgentTaskPrFinalizationBackend
                .publish_tree(_path, _candidate, _parent, _head, _message, _dates);
        }
        self.committed = true;
        self.commit_calls += 1;
        self.candidate_base_sha = Some(_parent.to_string());
        Ok("candidate-sha".into())
    }

    fn hydrate_run_in_store(
        &mut self,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        _run_id: &str,
    ) -> Result<AgentTaskPrDurableRun> {
        if self.hydrate_error {
            return Err(Error::validation_invalid_argument(
                "run_id",
                "durable run was not found",
                None,
                None,
            ));
        }
        if let Some(run_id) = self.hydrate_run_id.as_deref() {
            return RealAgentTaskPrFinalizationBackend
                .hydrate_run_in_store(lifecycle_store, run_id);
        }
        Ok(self.lifecycle.clone().unwrap_or_default())
    }
    fn hydrate_gate_proof_in_store(
        &mut self,
        _lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        _run_id: &str,
    ) -> Result<AgentTaskPrDurableGateProof> {
        self.gate_proof.clone().ok_or_else(|| {
            Error::validation_invalid_argument(
                "run_id",
                "normal finalization requires durable deterministic gate proof",
                None,
                None,
            )
        })
    }
    fn hydrate_optional_gate_proof_in_store(
        &mut self,
        _lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        _run_id: &str,
    ) -> Result<Option<AgentTaskPrDurableGateProof>> {
        Ok(self.gate_proof.clone())
    }
    fn current_branch(&mut self, _path: &str) -> Result<String> {
        Ok(if self.branch.is_empty() {
            "fix/cook".to_string()
        } else {
            self.branch.clone()
        })
    }

    fn resolve_base(&mut self, _path: &str, base: &str) -> Result<AgentTaskPrResolvedBase> {
        Ok(self
            .resolved_base
            .clone()
            .unwrap_or_else(|| AgentTaskPrResolvedBase {
                reference: base.to_string(),
                sha: String::new(),
            }))
    }

    fn resolve_verified_base(
        &mut self,
        _path: &str,
        verified_base_sha: &str,
    ) -> Result<AgentTaskPrResolvedBase> {
        Ok(self
            .resolved_base
            .clone()
            .unwrap_or_else(|| AgentTaskPrResolvedBase {
                reference: verified_base_sha.to_string(),
                sha: verified_base_sha.to_string(),
            }))
    }

    fn publication_base_sha(&mut self, _path: &str, _base: &str) -> Result<Option<String>> {
        self.publication_observed_after_pr_lookup = self.pr_lookup_complete;
        if self.real_git {
            return RealAgentTaskPrFinalizationBackend.publication_base_sha(_path, _base);
        }
        Ok(self.publication_base_sha.clone())
    }

    fn publication_head_sha(&mut self, _path: &str, _head: &str) -> Result<Option<String>> {
        if self.real_git {
            return RealAgentTaskPrFinalizationBackend.publication_head_sha(_path, _head);
        }
        Ok(self.publication_head_sha.clone())
    }

    fn publication_divergence(
        &mut self,
        _path: &str,
        _branch: &str,
        _verified_base_sha: &str,
        _live_sha: &str,
    ) -> Option<(u64, u64)> {
        if self.real_git {
            return RealAgentTaskPrFinalizationBackend.publication_divergence(
                _path,
                _branch,
                _verified_base_sha,
                _live_sha,
            );
        }
        self.publication_base_behind_by.map(|behind| (0, behind))
    }

    fn reconcile_with_target(
        &mut self,
        options: &AgentTaskPrFinalizationOptions,
        target: &PublicationTarget,
        candidate: &crate::agent_task::AgentTaskCandidate,
        gated_base: &str,
        original_commit: &str,
        promotion: Option<&crate::agent_task_promotion::AgentTaskPromotionReport>,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    ) -> Result<TargetMove> {
        self.reconcile_calls += 1;
        if self.real_git {
            let injected = self.reverified_gates.take();
            return super::reverification::reconcile_with_target(
                options,
                target,
                candidate,
                gated_base,
                original_commit,
                promotion,
                |promotion, replayed| match injected {
                    Some(gates) => {
                        let mut verified = promotion.clone();
                        verified.candidate = Some(replayed.clone());
                        verified.gate_results = gates;
                        Ok(verified)
                    }
                    None => super::reverification::run_publication_gates(
                        options,
                        promotion,
                        replayed,
                        lifecycle_store,
                    ),
                },
            );
        }
        if target.moved_from(gated_base).is_none() {
            return Ok(TargetMove::Unmoved);
        }
        // Without a scripted verdict the move is what a manual finalization
        // sees: no gate contract to re-run.
        Ok(self.target_move.take().unwrap_or(TargetMove::Unverifiable {
            blocked: Vec::new(),
        }))
    }

    fn validate_publication_identity(
        &mut self,
        _path: &str,
    ) -> Result<homeboy_core::git::GitIdentityProof> {
        if self.identity_error {
            return Err(Error::validation_invalid_argument(
                "git_identity",
                "effective repository-local Git identity does not match the origin host policy",
                None,
                Some(vec!["configure_repository_local_identity".to_string()]),
            ));
        }
        Ok(homeboy_core::git::GitIdentityProof {
            host: "git.example.test".to_string(),
            name: "Homeboy Bot".to_string(),
            email: "bot@example.test".to_string(),
            committer_name: "Homeboy Bot".to_string(),
            committer_email: "bot@example.test".to_string(),
            commit_sha: None,
            scope: "repository_local".to_string(),
        })
    }

    fn push_branch(
        &mut self,
        _path: &str,
        commit_sha: &str,
        head: &str,
    ) -> Result<AgentTaskPublicationGitTracking> {
        if self.real_git {
            return RealAgentTaskPrFinalizationBackend.push_branch(_path, commit_sha, head);
        }
        if self.push_error {
            return Err(Error::git_command_failed("git push failed"));
        }
        self.pushed = true;
        self.push_calls += 1;
        self.publication_events.push(format!("push {commit_sha}"));
        self.pushed_commit_sha = Some(commit_sha.to_string());
        Ok(AgentTaskPublicationGitTracking {
            local_branch: head.to_string(),
            remote: "origin".to_string(),
            upstream_ref: format!("refs/remotes/origin/{head}"),
            verified_remote_sha: self
                .remote_ref_unchanged
                .clone()
                .unwrap_or_else(|| "candidate-sha".to_string()),
        })
    }

    fn find_open_pr(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        _base: &str,
        _head: &str,
    ) -> Result<Option<AgentTaskPrRef>> {
        self.component_ids.push(_component_id.map(str::to_string));
        self.pr_lookup_complete = true;
        Ok(self.existing_pr.clone())
    }

    fn find_merged_pr(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        _base: &str,
        _head: &str,
    ) -> Result<Option<AgentTaskPrRef>> {
        self.component_ids.push(_component_id.map(str::to_string));
        Ok(self.merged_pr.clone())
    }

    fn open_pr_title(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        _number: u64,
    ) -> Result<Option<String>> {
        self.component_ids.push(_component_id.map(str::to_string));
        Ok(self.existing_title.clone())
    }

    fn open_pr_body(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        _number: u64,
    ) -> Result<Option<String>> {
        Ok(self.existing_body.clone())
    }

    fn create_pr(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        _base: &str,
        _head: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<AgentTaskPrRef> {
        self.component_ids.push(_component_id.map(str::to_string));
        if self.create_error {
            return Err(Error::git_command_failed("gh pr create failed"));
        }
        if let Some(concurrent) = self.concurrent_pr.take() {
            let url = concurrent.url.clone();
            self.existing_pr = Some(concurrent);
            return Err(Error::git_command_failed(format!(
                "gh pr failed: a pull request for branch \"{_head}\" into branch \"{_base}\" already exists:\n{url}"
            )));
        }
        self.created = true;
        self.last_title = Some(title.to_string());
        self.created_draft = draft;
        self.create_calls += 1;
        self.last_body = body.to_string();
        Ok(AgentTaskPrRef {
            number: 123,
            url: "https://github.com/Extra-Chill/homeboy/pull/123".to_string(),
            is_draft: draft,
        })
    }

    fn update_pr(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<AgentTaskPrRef> {
        self.component_ids.push(_component_id.map(str::to_string));
        self.updated = true;
        self.last_title = Some(title.to_string());
        self.last_body = body.to_string();
        Ok(AgentTaskPrRef {
            number,
            url: format!("https://github.com/Extra-Chill/homeboy/pull/{}", number),
            is_draft: false,
        })
    }

    fn mark_pr_ready(
        &mut self,
        _component_id: Option<&str>,
        _path: &str,
        number: u64,
    ) -> Result<()> {
        self.publication_events.push(format!("ready #{number}"));
        Ok(())
    }

    fn verify_publication_binding(
        &mut self,
        _path: &str,
        _base: &str,
        _head: &str,
        candidate_sha: &str,
        changed_files: &[String],
        _pr: &AgentTaskPrRef,
    ) -> Result<AgentTaskPublicationBinding> {
        self.publication_binding_calls += 1;
        self.publication_events.push("verify_pr_head".to_string());
        if self.read_failure {
            return Err(Error::git_command_failed("gh read unavailable"));
        }
        if self.binding_io_failures > 0 {
            self.binding_io_failures -= 1;
            return Err(Error::internal_io(
                "read temporarily unavailable",
                Some("binding config read".into()),
            ));
        }
        Ok(self
            .publication_binding
            .clone()
            .unwrap_or_else(|| AgentTaskPublicationBinding {
                candidate_sha: candidate_sha.to_string(),
                candidate_tree: "candidate-tree".to_string(),
                remote_sha: candidate_sha.to_string(),
                pr_head_sha: self
                    .merged_pr
                    .as_ref()
                    .filter(|merged| merged.number == _pr.number)
                    .and(self.merged_pr_head_sha.clone())
                    .unwrap_or_else(|| candidate_sha.to_string()),
                repository: "Extra-Chill/homeboy".to_string(),
                head_repository: "Extra-Chill/homeboy".to_string(),
                changed_files: changed_files.to_vec(),
            }))
    }
}

/// A gate that also fails on base does not verify the candidate (#19943), so
/// an accepted inherited gate result never crosses the finalization boundary.
#[test]
fn refuses_accepted_inherited_gate_at_finalization() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };
    let mut options = options();

    let mut inherited = options.normalized_gate_results[0].clone();
    inherited.id = "baseline-check".to_string();
    inherited.name = "cargo test baseline_check".to_string();
    inherited.status = HomeboyGateStatus::AcceptedInheritedFailure;
    options.normalized_gate_results.push(inherited);

    let error = finalize_pr_with_backend(options, &mut backend)
        .expect_err("baseline-red gate does not publish");
    assert!(
        error.message.contains("cargo test baseline_check"),
        "{}",
        error.message
    );
    assert!(!backend.created && !backend.committed && !backend.pushed);
}

#[test]
fn published_body_warns_only_for_added_evidence_notes() {
    let evidence = "Observed the expected behavior in the focused fixture.";
    let notes = ["evidence/x.md", "docs/evidence/y.md"];
    let unrelated = ["src/evidence/new.rs", "docs/evidence-policy.md"];
    for (added_paths, warns) in [(notes, true), (unrelated, false)] {
        let mut backend = MockBackend {
            changed_files: added_paths
                .into_iter()
                .chain(["evidence/old.md"])
                .map(String::from)
                .collect(),
            added_paths: added_paths.map(String::from).to_vec(),
            ..Default::default()
        };
        let mut request = options();
        request.review_dossier.evidence.push(
            crate::agent_task_review_dossier::AgentTaskReviewEvidence {
                summary: evidence.into(),
                url: None,
            },
        );
        finalize_pr_with_backend(request, &mut backend).expect("candidate remains publishable");
        assert_eq!(
            backend
                .last_body
                .contains("Warning: candidate adds repository evidence notes:"),
            warns
        );
        assert!(backend.last_body.contains("## Evidence"));
        assert!(backend.last_body.contains(evidence));
        for note in notes {
            assert_eq!(backend.last_body.contains(note), warns, "{note}");
        }
    }
}

#[test]
fn creates_new_pr_after_green_gates() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };

    let report = finalize_pr_with_backend(options(), &mut backend).expect("finalized");

    assert_eq!(report.status.as_str(), "review_ready");
    assert_eq!(report.pr_action, "created");
    assert_eq!(report.pr_number, Some(123));
    assert!(backend.created);
    assert_eq!(backend.commit_calls, 1);
    assert_eq!(backend.push_calls, 1);
    assert_eq!(backend.pushed_commit_sha.as_deref(), Some("candidate-sha"));
    assert!(backend.last_body.contains("## Summary"));
    assert!(backend.last_body.contains("## Verification"));
    assert!(backend
        .last_body
        .contains("- `cargo test agent_task_finalization`; expect passes."));
    assert_eq!(
        backend
            .last_body
            .matches("operator-finalized; no Homeboy provider execution")
            .count(),
        1
    );
    assert!(backend.last_body.contains("## How to test"));
    assert!(!backend.last_body.contains("## AI assistance"));
    assert!(!backend.last_body.contains("Publication intent"));
    assert_eq!(report.publication_intent.action, "review_request");
    assert_eq!(report.publication_intent.target.kind, "code_review");
    assert_eq!(
        report.publication_intent.target.adapter.as_deref(),
        Some("github_pull_request")
    );
    assert_eq!(
        report.publication_proof.adapter_action.as_deref(),
        Some("created")
    );
    assert_eq!(
        report.publication_proof.adapter_ref.as_deref(),
        Some("https://github.com/Extra-Chill/homeboy/pull/123")
    );
    assert_eq!(report.finalization_outcome.status, "review_ready");
    assert_eq!(
        report.finalization_outcome.publication_status,
        "review_ready"
    );
    assert_eq!(report.finalization_outcome.publication_action, "created");
    assert_eq!(report.finalization_outcome.base, "main");
    assert_eq!(report.finalization_outcome.head, "fix/cook");
    assert_eq!(report.finalization_outcome.pr_number, Some(123));
    assert_eq!(
        report.finalization_outcome.pr_url.as_deref(),
        Some("https://github.com/Extra-Chill/homeboy/pull/123")
    );
    assert_eq!(
        report.finalization_outcome.changed_files,
        vec!["src/lib.rs"]
    );
    assert!(report.finalization_outcome.committed);
    assert!(report.finalization_outcome.pushed);
    assert!(report.finalization_outcome.published);
    assert_eq!(
        report.publication_proof.publication_sha.as_deref(),
        report
            .publication_proof
            .git_tracking
            .as_ref()
            .map(|tracking| tracking.verified_remote_sha.as_str())
    );
    assert_eq!(
        report
            .publication_proof
            .git_identity
            .as_ref()
            .map(|proof| proof.host.as_str()),
        Some("git.example.test")
    );
    assert_eq!(
        report
            .publication_proof
            .git_tracking
            .as_ref()
            .map(|tracking| tracking.upstream_ref.as_str()),
        Some("refs/remotes/origin/fix/cook")
    );
    assert_eq!(
        report
            .publication_proof
            .git_identity
            .as_ref()
            .and_then(|proof| proof.commit_sha.as_deref()),
        Some("candidate-sha")
    );
    assert_eq!(backend.publication_binding_calls, 1);
    assert_eq!(
        report
            .publication_proof
            .binding
            .as_ref()
            .map(|binding| binding.pr_head_sha.as_str()),
        Some("candidate-sha")
    );
}

/// #19786: a push that "succeeds" while the remote branch keeps its old
/// commit is lost work. Finalization fails with a typed blocker naming both
/// SHAs and never opens or reports a PR.
#[test]
fn push_that_leaves_remote_branch_unchanged_fails_publication() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        remote_ref_unchanged: Some("d8db5a67f9".to_string()),
        ..Default::default()
    };

    let error = finalize_pr_with_backend(options(), &mut backend)
        .expect_err("publication not on the remote must fail");

    assert_eq!(error.details["field"], "publication_not_on_remote");
    assert_eq!(
        error.details["blocker"]["kind"],
        "publication_not_on_remote"
    );
    assert_eq!(error.details["blocker"]["expected_sha"], "candidate-sha");
    assert_eq!(error.details["blocker"]["observed_sha"], "d8db5a67f9");
    assert_eq!(backend.push_calls, 1);
    assert!(!backend.created);
    assert!(!backend.updated);
    assert_eq!(backend.publication_binding_calls, 0);
}

#[test]
fn stale_pr_head_cannot_mask_a_remote_ref_mismatch_after_push() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".into()],
        publication_binding: Some(AgentTaskPublicationBinding {
            candidate_sha: "candidate-sha".into(),
            candidate_tree: "candidate-tree".into(),
            remote_sha: "advanced-sha".into(),
            pr_head_sha: "old-cache-sha".into(),
            repository: "Extra-Chill/homeboy".into(),
            head_repository: "Extra-Chill/homeboy".into(),
            changed_files: vec!["src/lib.rs".into()],
        }),
        ..Default::default()
    };
    let error = finalize_pr_with_backend(options(), &mut backend).unwrap_err();
    assert_eq!(error.details["blocker"]["expected_sha"], "candidate-sha");
    assert_eq!(error.details["blocker"]["observed_sha"], "advanced-sha");
    assert!(backend.created);
    assert_eq!(backend.publication_binding_calls, 1);
}

#[test]
fn adopts_a_pr_a_concurrent_publication_created_after_the_lookup() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        concurrent_pr: Some(AgentTaskPrRef {
            number: 683,
            url: "https://github.com/Extra-Chill/homeboy/pull/683".to_string(),
            is_draft: false,
        }),
        ..Default::default()
    };

    let report = finalize_pr_with_backend(options(), &mut backend).expect("adopted");

    assert_eq!(report.status.as_str(), "review_ready");
    assert_eq!(report.pr_action, "updated");
    assert_eq!(report.pr_number, Some(683));
    assert!(backend.updated);
    assert!(!backend.created);
    assert_eq!(backend.publication_binding_calls, 1);
}

#[test]
fn other_create_failures_still_fail_publication() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        create_error: true,
        ..Default::default()
    };

    let error = finalize_pr_with_backend(options(), &mut backend).expect_err("create fails");
    assert!(error.message.contains("gh pr create failed"));
    assert!(backend.committed && backend.pushed);
    assert!(!backend.updated);
}

#[test]
fn cook_form_title_fresh_and_existing_pr_precedence() {
    let form_title = "Require a specific Cook review title";
    let mut fresh = MockBackend {
        changed_files: vec!["src/lib.rs".into()],
        ..Default::default()
    };
    let mut request = options();
    request.title = form_title.into();
    request.cook_form_title = Some(form_title.into());
    request.draft_pr = true;
    finalize_pr_with_backend(request.clone(), &mut fresh).unwrap();
    assert_eq!(fresh.last_title.as_deref(), Some(form_title));

    for (existing_title, expected) in [
        ("Cook homeboy", form_title),
        (
            "Operator-edited specific title",
            "Operator-edited specific title",
        ),
    ] {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".into()],
            existing_pr: Some(AgentTaskPrRef {
                number: 77,
                url: "https://github.com/Extra-Chill/homeboy/pull/77".into(),
                is_draft: true,
            }),
            existing_title: Some(existing_title.into()),
            ..Default::default()
        };
        finalize_pr_with_backend(request.clone(), &mut backend).unwrap();
        assert_eq!(backend.last_title.as_deref(), Some(expected));
    }

    request.title = "Explicit --title".into();
    request.cook_form_title = None;
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".into()],
        existing_pr: Some(AgentTaskPrRef {
            number: 77,
            url: "https://github.com/Extra-Chill/homeboy/pull/77".into(),
            is_draft: true,
        }),
        existing_title: Some("Operator-edited specific title".into()),
        ..Default::default()
    };
    finalize_pr_with_backend(request, &mut backend).unwrap();
    assert_eq!(backend.last_title.as_deref(), Some("Explicit --title"));
}

#[test]
fn preflight_validates_without_publishing_or_git_tracking() {
    // #9798 / #9802: the validation-only (`!publish`) finalization path performs
    // no commit/push, so its publication proof must record no git tracking. This
    // guards the report(...) call that regressed to a missing git_tracking arg
    // and locks the "validated" projection's contract.
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };

    let report = preflight_pr_with_backend(options(), &mut backend).expect("preflight validated");

    assert_eq!(report.status.as_str(), "validated");
    assert_eq!(report.pr_action, "none");
    assert_eq!(report.pr_number, None);
    assert!(report.pr_url.is_none());

    // No publication mutation happened.
    assert!(!backend.committed);
    assert!(!backend.pushed);
    assert!(!backend.created);
    assert_eq!(backend.commit_calls, 0);
    assert_eq!(backend.push_calls, 0);
    assert!(!report.finalization_outcome.published);

    // Identity is still proven (validation resolves it), but there is no
    // publication git tracking because nothing was pushed.
    assert!(report.publication_proof.git_identity.is_some());
    assert!(
        report.publication_proof.git_tracking.is_none(),
        "validation-only publication proof must not carry git tracking"
    );
}

#[test]
fn finalization_rejects_identity_mismatch_before_any_publication_mutation() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        identity_error: true,
        ..Default::default()
    };

    let error = finalize_pr_with_backend(options(), &mut backend).expect_err("identity mismatch");

    assert!(error.message.contains("repository-local Git identity"));
    assert!(!backend.committed);
    assert!(!backend.pushed);
    assert!(!backend.created);
}

#[test]
fn finalization_pins_verified_base_and_reports_live_base_observation() {
    // (live base, observed behind-by, recorded behind-by, body line)
    for (live, observed_behind_by, behind_by, body_line) in [
        (
            Some("advanced-base"),
            Some(19),
            Some(19),
            "Base `main`@`verified-base` target now `advanced-base`, re-verified: no.",
        ),
        (
            Some("verified-base"),
            None,
            Some(0),
            "Base `main`@`verified-base` unchanged.",
        ),
        (
            None,
            None,
            None,
            "Base `main`@`verified-base` (publication state not recorded).",
        ),
    ] {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            resolved_base: Some(AgentTaskPrResolvedBase {
                reference: "refs/homeboy/finalization/base/main".to_string(),
                sha: "verified-base".to_string(),
            }),
            publication_base_sha: live.map(str::to_string),
            publication_base_behind_by: observed_behind_by,
            ..Default::default()
        };

        let report = finalize_pr_with_backend(options(), &mut backend).expect("finalized");

        assert_eq!(backend.candidate_base_sha.as_deref(), Some("verified-base"));
        assert!(backend.created);
        assert!(backend.publication_observed_after_pr_lookup);
        let target = &report.publication_intent.target;
        assert_eq!(target.verified_base_sha.as_deref(), Some("verified-base"));
        assert_eq!(target.publication_base_sha.as_deref(), live);
        assert_eq!(target.publication_base_behind_by, behind_by);
        assert_eq!(
            report
                .review_dossier
                .verified_base
                .as_ref()
                .and_then(|base| base.publication_sha.as_deref()),
            live
        );
        assert!(
            backend.last_body.contains(body_line),
            "{}",
            backend.last_body
        );
    }
}

#[test]
fn finalization_requires_an_explicit_verified_base_snapshot() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };
    let mut finalization_options = options();
    finalization_options.verified_base_sha = None;

    let error = finalize_pr_with_backend(finalization_options, &mut backend)
        .expect_err("missing snapshot is rejected");

    assert!(error.message.contains("immutable base SHA"));
    assert!(!backend.created);
}

#[test]
fn pr_body_labels_ci_equivalent_gates() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };
    let mut options = options();
    options.normalized_gate_results = vec![HomeboyGateResult::new(
        "gate-1",
        "required project gate",
        HomeboyGateKind::Command,
        HomeboyGateStatus::Passed,
    )
    .evidence(json!({
        "command": ["sh", "-lc", "project verify"],
        "exit_code": 0,
        "ci_equivalent": true,
    }))];

    finalize_pr_with_backend(options, &mut backend).expect("finalized");

    assert!(backend.last_body.contains("## Verification"));
    assert!(backend.last_body.contains("required project gate"));
}

#[test]
fn updates_existing_pr_for_same_branch() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        existing_pr: Some(AgentTaskPrRef {
            number: 77,
            url: "https://github.com/Extra-Chill/homeboy/pull/77".to_string(),
            is_draft: false,
        }),
        ..Default::default()
    };

    let mut finalization_options = options();
    finalization_options.component_id = Some("admitted-component".to_string());
    let report = finalize_pr_with_backend(finalization_options, &mut backend).expect("finalized");

    assert_eq!(report.status.as_str(), "review_ready");
    assert_eq!(report.pr_action, "updated");
    assert_eq!(report.pr_number, Some(77));
    assert!(backend.updated);
    assert!(!backend.created);
    assert_eq!(
        backend.component_ids,
        vec![
            Some("admitted-component".to_string()),
            Some("admitted-component".to_string()),
        ]
    );
}

#[test]
fn updating_an_existing_pr_keeps_the_body_a_person_wrote() {
    // A Cook publishing to a hand-written `--task-url` PR replaced its
    // description with the rendered dossier (#20431).
    let publish = |existing_body: Option<&str>| {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            existing_pr: Some(AgentTaskPrRef {
                number: 77,
                url: "https://github.com/Extra-Chill/homeboy/pull/77".to_string(),
                is_draft: false,
            }),
            existing_body: existing_body.map(str::to_string),
            ..Default::default()
        };
        finalize_pr_with_backend(options(), &mut backend).expect("finalized");
        backend.last_body
    };
    let fresh = publish(None);
    assert!(fresh.starts_with("<!-- homeboy:publication:start -->"));

    let human = "## Why\n\nHand-written context.";
    let appended = publish(Some(human));
    assert!(appended.starts_with(human), "{appended}");
    assert!(appended.ends_with(&fresh), "{appended}");

    let refreshed = publish(Some(&format!(
        "{human}\n\n<!-- homeboy:publication:start -->\nstale\n<!-- homeboy:publication:end -->\n\nFooter"
    )));
    assert_eq!(refreshed, format!("{human}\n\n{fresh}\n\nFooter"));
}

#[test]
fn draft_policy_and_existing_pr_draft_state_decide_publication_status() {
    // (draft policy, existing PR draft state, expected created, expected status)
    for (draft_pr, existing_draft, created, status) in [
        (true, None, true, "draft_published"),
        (true, Some(false), false, "review_ready"),
        (true, Some(true), false, "draft_published"),
        (false, Some(true), false, "draft_published"),
    ] {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            existing_pr: existing_draft.map(|is_draft| AgentTaskPrRef {
                number: 77,
                url: "https://github.com/Extra-Chill/homeboy/pull/77".to_string(),
                is_draft,
            }),
            ..Default::default()
        };
        let mut finalization = options();
        finalization.draft_pr = draft_pr;

        let report = finalize_pr_with_backend(finalization, &mut backend).expect("finalized");

        let case = format!("draft_pr={draft_pr} existing_draft={existing_draft:?}");
        assert_eq!(backend.created, created, "{case}");
        assert_eq!(backend.created_draft, created, "{case}");
        assert_eq!(backend.updated, !created, "{case}");
        assert_eq!(report.status.as_str(), status, "{case}");
        assert_eq!(report.finalization_outcome.status, status, "{case}");
    }
}

#[test]
fn publish_ready_marks_draft_pr_ready_only_after_pushing_and_verifying_candidate_head() {
    use homeboy_core::defaults::AgentTaskPublishMode;
    // (publish mode, forced draft policy, expected events, expected status)
    for (mode, draft_pr, events, status) in [
        (
            AgentTaskPublishMode::Draft,
            false,
            vec!["push candidate-sha", "verify_pr_head"],
            "draft_published",
        ),
        (
            AgentTaskPublishMode::Ready,
            false,
            vec!["push candidate-sha", "verify_pr_head", "ready #77"],
            "review_ready",
        ),
        // `ready` never overrides a draft the publication policy requires.
        (
            AgentTaskPublishMode::Ready,
            true,
            vec!["push candidate-sha", "verify_pr_head"],
            "draft_published",
        ),
    ] {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            existing_pr: Some(AgentTaskPrRef {
                number: 77,
                url: "https://github.com/Extra-Chill/homeboy/pull/77".to_string(),
                is_draft: true,
            }),
            ..Default::default()
        };
        let mut finalization = options();
        finalization.publish_mode = mode;
        finalization.draft_pr = draft_pr;

        let report = finalize_pr_with_backend(finalization, &mut backend).expect("finalized");

        let case = format!("mode={mode:?} draft_pr={draft_pr}");
        assert_eq!(backend.publication_events, events, "{case}");
        assert_eq!(report.status.as_str(), status, "{case}");
        assert_eq!(report.pr_draft, Some(status != "review_ready"), "{case}");
    }
}

#[test]
fn publish_ready_never_marks_a_pr_ready_on_a_stale_head() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        existing_pr: Some(AgentTaskPrRef {
            number: 77,
            url: "https://github.com/Extra-Chill/homeboy/pull/77".to_string(),
            is_draft: true,
        }),
        publication_binding: Some(AgentTaskPublicationBinding {
            candidate_sha: "candidate-sha".to_string(),
            candidate_tree: "candidate-tree".to_string(),
            remote_sha: "candidate-sha".to_string(),
            pr_head_sha: "older-sha".to_string(),
            repository: "Extra-Chill/homeboy".to_string(),
            head_repository: "Extra-Chill/homeboy".to_string(),
            changed_files: vec!["src/lib.rs".to_string()],
        }),
        ..Default::default()
    };
    let mut finalization = options();
    finalization.publish_mode = homeboy_core::defaults::AgentTaskPublishMode::Ready;

    finalize_pr_with_backend(finalization, &mut backend).expect_err("stale PR head");

    assert!(
        !backend
            .publication_events
            .iter()
            .any(|event| event.starts_with("ready")),
        "{:?}",
        backend.publication_events
    );
}

fn partial_delivery() -> Vec<homeboy_control_plane_contract::CookDeliveryItem> {
    use homeboy_control_plane_contract::{CookDeliveryItem, CookDeliveryItemStatus};
    vec![
        CookDeliveryItem {
            item: "Parse the new flag".to_string(),
            status: CookDeliveryItemStatus::Delivered,
            reason: None,
        },
        CookDeliveryItem {
            item: "Migrate stored records".to_string(),
            status: CookDeliveryItemStatus::NotDelivered,
            reason: Some("needs a schema decision".to_string()),
        },
    ]
}

#[test]
fn delivery_status_controls_draft_publication() {
    for (item_count, draft, status) in [(1, false, "review_ready"), (2, true, "succeeded_partial")]
    {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            ..Default::default()
        };
        let mut finalization = options();
        finalization.review_dossier.delivery = partial_delivery();
        finalization.review_dossier.delivery.truncate(item_count);

        let report = finalize_pr_with_backend(finalization, &mut backend).expect(status);

        assert!(backend.created, "{status}");
        assert_eq!(backend.created_draft, draft, "{status}");
        assert_eq!(report.status.as_str(), status);
        assert_eq!(report.finalization_outcome.status, status);
        assert_eq!(report.pr_draft, Some(draft), "{status}");
        assert_eq!(report.review_dossier.delivery.len(), item_count, "{status}");
    }
}

#[test]
fn cook_task_proof_decides_closes_or_refs_and_draft_state_together() {
    use crate::agent_task_review_dossier::{
        AgentTaskReviewIssueRelationship, AgentTaskReviewIssueRelationshipKind as Kind,
        AgentTaskReviewRepro as Repro, AiReviewCompletion as Completion,
    };
    let verified = Some(Repro::Verified);
    let complete = Some(Completion::Complete);
    // (case, repro, undelivered, completion, existing PR (draft, body),
    //  task relationship kind, expected body line, expected draft)
    #[allow(clippy::type_complexity)]
    let cases: &[(
        &str,
        Option<Repro>,
        bool,
        Option<Completion>,
        Option<(bool, &str)>,
        Kind,
        &str,
        bool,
    )] = &[
        (
            "proven",
            verified,
            false,
            complete,
            None,
            Kind::Closes,
            "Closes #3678",
            false,
        ),
        (
            "no repro gate",
            Some(Repro::None),
            false,
            complete,
            None,
            Kind::Closes,
            "Refs #3678",
            true,
        ),
        (
            "repro failed",
            Some(Repro::FailedOnCandidate),
            false,
            complete,
            None,
            Kind::Closes,
            "Refs #3678",
            true,
        ),
        (
            "not delivered",
            verified,
            true,
            complete,
            None,
            Kind::Closes,
            "Refs #3678",
            true,
        ),
        (
            "no form verdict",
            verified,
            false,
            None,
            None,
            Kind::Closes,
            "Refs #3678",
            true,
        ),
        (
            "form incomplete",
            verified,
            false,
            Some(Completion::Incomplete),
            None,
            Kind::Closes,
            "Refs #3678",
            true,
        ),
        (
            "rework proves",
            verified,
            false,
            complete,
            Some((true, "Refs #3678\n\n<a id=\"cook-run\"></a>")),
            Kind::Refs,
            "Closes #3678",
            true,
        ),
        (
            "rework unproven",
            Some(Repro::FailedOnCandidate),
            false,
            None,
            Some((false, "Closes #3678\n\n<a id=\"cook-run\"></a>")),
            Kind::Closes,
            "Refs #3678",
            false,
        ),
        (
            "cross repo",
            Some(Repro::None),
            false,
            None,
            None,
            Kind::RelatesTo,
            "Relates to Extra-Chill/other#3678",
            true,
        ),
    ];
    for (case, repro, undelivered, completion, existing, kind, line, draft) in cases.iter().cloned()
    {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            existing_pr: existing.map(|(is_draft, _)| AgentTaskPrRef {
                number: 77,
                url: "https://github.com/Extra-Chill/homeboy/pull/77".into(),
                is_draft,
            }),
            existing_body: existing.map(|(_, body)| body.to_string()),
            ..Default::default()
        };
        let mut finalization = options();
        finalization.review_dossier.repro = repro;
        finalization.review_dossier.completion = completion;
        if undelivered {
            finalization.review_dossier.delivery = partial_delivery();
        }
        finalization.review_dossier.source_relationships = vec![AgentTaskReviewIssueRelationship {
            kind: kind.clone(),
            reference: if kind == Kind::RelatesTo {
                "Extra-Chill/other#3678".into()
            } else {
                "#3678".into()
            },
            explicit_close: false,
        }];

        let report = finalize_pr_with_backend(finalization, &mut backend).expect(case);

        let relationship_lines = backend
            .last_body
            .lines()
            .filter(|body_line| {
                ["Closes ", "Refs ", "Relates to "]
                    .iter()
                    .any(|prefix| body_line.starts_with(prefix))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            relationship_lines,
            vec![line],
            "{case}: {}",
            backend.last_body
        );
        assert_eq!(report.pr_draft, Some(draft), "{case}");
    }
}

#[test]
fn reports_no_changes_without_commit_push_or_pr() {
    let mut backend = MockBackend::default();

    let report = finalize_pr_with_backend(options(), &mut backend).expect("finalized");

    assert_eq!(report.status.as_str(), "no_changes");
    assert_eq!(report.pr_action, "none");
    assert_eq!(report.finalization_outcome.status, "no_changes");
    assert_eq!(report.finalization_outcome.publication_action, "none");
    assert!(!report.finalization_outcome.committed);
    assert!(!report.finalization_outcome.pushed);
    assert!(!report.finalization_outcome.published);
    assert!(!backend.committed);
    assert!(!backend.pushed);
    assert!(!backend.created);
    assert_eq!(backend.commit_calls, 0);
    assert_eq!(backend.push_calls, 0);
    assert!(report.publication_proof.git_tracking.is_none());
}

#[test]
fn refuses_protected_branch() {
    let mut backend = MockBackend {
        branch: "main".to_string(),
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };

    let error = finalize_pr_with_backend(options(), &mut backend).expect_err("blocked");

    assert!(error.message.contains("protected branch"));
    assert!(!backend.committed);
}

#[test]
fn refuses_red_gates() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };
    let mut options = options();
    options.gate_results[0].status = "failed".to_string();
    options.normalized_gate_results[0] = HomeboyGateResult::from(options.gate_results[0].clone());

    let error = finalize_pr_with_backend(options, &mut backend).expect_err("blocked");

    assert!(error.message.contains("green gates"));
    assert!(!backend.committed);
}

#[test]
fn requires_a_real_durable_run_unless_manual_mode_is_selected() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        hydrate_error: true,
        ..Default::default()
    };
    let mut options = options();
    options.manual_finalization = false;
    let error = finalize_pr_with_backend(options, &mut backend)
        .expect_err("missing run blocks finalization");
    assert!(error.message.contains("durable run was not found"));
    assert!(!backend.committed);
}

#[test]
fn manual_finalization_cannot_bypass_acceptance_for_an_existing_run_id() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let run_id = "manual-acceptance-bypass";
        let mut plan = AgentTaskPlan::new("manual-acceptance", Vec::new());
        plan.metadata = json!({
            "acceptance": { "authority": "independent-review", "policy": "release-v1" }
        });
        crate::agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
        let mut proof = successful_gate_proof();
        proof.run_id = run_id.to_string();
        proof.promotion.source.run_id = Some(run_id.to_string());
        proof.promotion.provenance = json!({
            "candidate": { "fingerprint": { "head": "candidate" } }
        });
        proof.promotion.verified_base = Some(
            crate::agent_task_promotion::AgentTaskPromotionVerifiedBase {
                base: "main".to_string(),
                sha: "verified-base".to_string(),
            },
        );
        crate::agent_task_lifecycle::record_promotion(
            run_id,
            serde_json::to_value(&proof.promotion).unwrap(),
        )
        .unwrap();

        let mut options = options();
        options.run_id = run_id.to_string();
        options.manual_finalization = true;
        let mut backend = MockBackend {
            lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
            gate_proof: Some(proof),
            ..Default::default()
        };
        let error =
            super::finalize_pr_with_backend(options, &mut backend, &ambient_store().unwrap())
                .unwrap_err();
        assert!(error.message.contains("awaiting_acceptance"));
        assert!(!backend.committed && !backend.pushed && !backend.created);
    });
}

/// A gate-passed candidate whose publication target moved after its gates
/// ran, re-verified on the moved tip with `status`.
fn moved_target_backend(status: HomeboyGateStatus, summary: &str) -> MockBackend {
    MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
        gate_proof: Some({
            let mut proof = successful_gate_proof();
            proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
            proof
        }),
        publication_base_sha: Some("moved-target-tip".to_string()),
        target_move: Some(super::reverification::reverified_verdict(
            "reverified-sha".to_string(),
            vec!["src/lib.rs".to_string()],
            vec![HomeboyGateResult::new(
                "gate-1",
                "1-verify-0924c888.txt",
                HomeboyGateKind::Command,
                status,
            )
            .summary(summary)],
            Vec::new(),
        )),
        ..Default::default()
    }
}

fn durable_options() -> AgentTaskPrFinalizationOptions {
    let mut options = options();
    options.manual_finalization = false;
    options.changed_files = vec!["src/lib.rs".to_string()];
    options
}

/// #20304: a candidate whose gates passed on an older target tip finalizes
/// once re-verification on the moved tip is green, and publishes the
/// re-verified commit.
#[test]
fn moved_target_finalizes_after_green_reverification() {
    let mut backend = moved_target_backend(HomeboyGateStatus::Passed, "cargo test passed");
    // The remote branch lands on the re-verified commit.
    backend.remote_ref_unchanged = Some("reverified-sha".to_string());
    let report = finalize_pr_with_backend(durable_options(), &mut backend)
        .expect("green re-verification finalizes");
    assert_eq!(backend.reconcile_calls, 1);
    assert!(backend.pushed && backend.created);
    assert_eq!(backend.pushed_commit_sha.as_deref(), Some("reverified-sha"));
    assert_eq!(
        report.publication_intent.target.publication_base_move,
        Some(PublicationBaseMove::Reverified)
    );
}

/// #20562: a target that has not moved since the gated base publishes the
/// gated candidate as is: no promotion gate runs during finalization.
#[test]
fn unmoved_target_runs_no_promotion_gates_during_finalization() {
    // Re-verification would come back red if it ran.
    let mut backend = moved_target_backend(HomeboyGateStatus::Failed, "tests failed");
    let options = durable_options();
    backend.publication_base_sha = options.verified_base_sha.clone();
    let report = finalize_pr_with_backend(options, &mut backend)
        .expect("a gated candidate on an unmoved target finalizes");
    assert!(backend.target_move.is_some(), "no re-verification ran");
    assert!(backend.pushed && backend.created);
    assert_eq!(backend.pushed_commit_sha.as_deref(), Some("candidate-sha"));
    assert_eq!(
        report.publication_intent.target.publication_base_move,
        Some(PublicationBaseMove::Unmoved)
    );
}

/// #20562: a target that moved only by commits disjoint from the candidate
/// publishes the clean merge without re-running gates, and records why.
#[test]
fn disjoint_target_delta_skips_reverification_and_records_it() {
    let mut backend = moved_target_backend(HomeboyGateStatus::Failed, "tests failed");
    backend.target_move = Some(TargetMove::Disjoint {
        commit: "merged-sha".to_string(),
        changed_files: vec!["src/lib.rs".to_string()],
        target_commits: 2,
    });
    backend.remote_ref_unchanged = Some("merged-sha".to_string());
    let report = finalize_pr_with_backend(durable_options(), &mut backend)
        .expect("a disjoint target delta finalizes without re-verification");
    assert_eq!(backend.reconcile_calls, 1);
    assert_eq!(backend.pushed_commit_sha.as_deref(), Some("merged-sha"));
    let target = &report.publication_intent.target;
    assert_eq!(
        target.publication_base_move,
        Some(PublicationBaseMove::Disjoint { target_commits: 2 })
    );
    assert!(
        backend
            .last_body
            .contains("re-verified: skipped (disjoint, 2 commits)"),
        "{}",
        backend.last_body
    );
}

pub(crate) fn finalize_with_three_reverified_gates(
    store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> (
    AgentTaskPrFinalizationReport,
    serde_json::Value,
    serde_json::Value,
) {
    let mut options = durable_options();
    options.run_id = run_id.to_string();
    options.gate_results.clear(); // Automatic Cook uses normalized gates only.
    let mut backend = moved_target_backend(HomeboyGateStatus::Passed, "cargo test passed");
    backend.remote_ref_unchanged = Some("reverified-sha".to_string());
    let proof = backend.gate_proof.as_mut().unwrap();
    proof.run_id = run_id.to_string();
    proof.promotion.source.run_id = Some(run_id.to_string());
    let Some(TargetMove::Reverified {
        gates,
        verified_commands: scripted_commands,
        ..
    }) = backend.target_move.as_mut()
    else {
        panic!("a green re-verification is scripted");
    };
    for (id, name) in [("reverified-lint", "lint"), ("reverified-build", "build")] {
        gates.push(HomeboyGateResult::new(
            id,
            name,
            HomeboyGateKind::Command,
            HomeboyGateStatus::Passed,
        ));
    }
    for (gate, command) in gates.iter_mut().zip(["test", "clippy", "build"]) {
        gate.evidence = serde_json::json!({
            "command": ["cargo", command],
            "exit_code": 0,
            "stdout": (0..100).map(|i| format!("cargo {command}: fixture crate {i:03} ... done\n")).collect::<String>(),
            "stderr": "",
        });
    }
    let expected_gates = serde_json::to_value(&*gates).unwrap();
    let verified_commands: Vec<_> = gates
        .iter()
        .map(
            |gate| crate::agent_task_review_dossier::AgentTaskReviewVerifiedCommand {
                elapsed_ms: None,
                command: format!("cargo {}", gate.evidence["command"][1].as_str().unwrap()),
                label: Some(gate.name.clone()),
                status: "succeeded".to_string(),
                test_execution_outcome: None,
                candidate_commit: "reverified-sha".to_string(),
                candidate_tree: "reverified-tree".to_string(),
                evidence_ref: gate.id.clone(),
                output: crate::agent_task_review_dossier::published_gate_output(
                    gate.evidence["stdout"].as_str().unwrap(),
                    "",
                ),
                total: None,
                passed: None,
                failed: None,
                ignored: None,
            },
        )
        .collect();
    let expected_commands = serde_json::to_value(&verified_commands).unwrap();
    *scripted_commands = verified_commands;
    let report = super::finalize_pr_with_backend(options, &mut backend, store).unwrap();
    (report, expected_gates, expected_commands)
}

#[test]
fn finalization_stores_one_proof_and_renders_reverified_gates() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = ambient_store().unwrap();
        let run_id = "cook-3678-attempt-1-4f0b66a4";
        let plan = AgentTaskPlan::new("finalization-plan", Vec::new());
        crate::agent_task_lifecycle::submit_plan_in_store(&store, &plan, Some(run_id)).unwrap();
        let (report, expected_gates, expected_commands) =
            finalize_with_three_reverified_gates(&store, run_id);
        let proof_id = report.proof.id.clone();
        let finalized = report.clone();
        crate::agent_task_lifecycle::record_cook_finalization_in_store(
            &store,
            run_id,
            serde_json::to_value(report).unwrap(),
        )
        .unwrap();

        let record = store.read_record(run_id).unwrap();
        let stored =
            crate::agent_task_service::recorded_finalization_receipt(&record.metadata).unwrap();
        let json = stored.to_string();
        assert_eq!(json.matches(&proof_id).count(), 1);
        // Each gate's evidence, including its output, is stored once: the
        // verified commands bind to the gate rather than restating it.
        for gate in expected_gates.as_array().unwrap() {
            let stdout = serde_json::to_string(&gate["evidence"]["stdout"]).unwrap();
            assert_eq!(json.matches(stdout.trim_matches('"')).count(), 1);
            assert_eq!(json.matches(gate["id"].as_str().unwrap()).count(), 1);
        }
        assert_eq!(stored["review_dossier"]["verified_commands"], json!([]));
        assert_eq!(stored["verification"]["targeted_checks_run"], json!([]));
        assert!(
            crate::agent_task_service::publication_receipt(stored)
                .revision
                .unwrap()
                .verification_passed
        );

        let mut rendered = stored.clone();
        render_finalization_report(&mut rendered);
        assert_eq!(rendered["normalized_gate_results"], expected_gates);
        assert_eq!(rendered["proof"]["gates"], expected_gates);
        assert_eq!(
            rendered["review_dossier"]["verified_commands"],
            expected_commands
        );
        assert_eq!(
            rendered["verification"]["targeted_checks_run"],
            json!(["cargo test", "cargo clippy", "cargo build"])
        );
        assert_eq!(rendered["publication_intent"]["proof"], rendered["proof"]);
        assert_eq!(rendered["publication_proof"]["proof"], rendered["proof"]);
        assert_eq!(
            serde_json::from_value::<AgentTaskPrFinalizationReport>(rendered.clone()).unwrap(),
            finalized
        );

        let payload = crate::agent_task_notify::test_terminal_payload(stored.clone());
        let legacy_payload = crate::agent_task_notify::test_terminal_payload(rendered);
        assert_eq!(
            serde_json::to_value(&payload).unwrap(),
            serde_json::to_value(legacy_payload).unwrap()
        );
        assert!(payload
            .facts
            .iter()
            .any(|fact| fact.label == "Gates" && fact.value == "3/3 passed"));
    });
}

/// #20338: a candidate cooked on an existing PR head whose head branch has not
/// moved fast-forwards that branch even though the PR's base branch moved. It
/// is neither re-verified against the base branch nor reported as red gates.
#[test]
fn pr_head_candidate_fast_forwards_when_only_the_base_branch_moved() {
    // Re-verification on the moved base branch would come back red.
    let mut backend = moved_target_backend(HomeboyGateStatus::Failed, "tests failed");
    backend.publication_head_sha = Some("verified-base".to_string());
    let mut options = durable_options();
    options.head = Some("pr-branch".to_string());
    let report = finalize_pr_with_backend(options, &mut backend)
        .expect("gated-green candidate on an unmoved PR head finalizes");
    assert!(backend.target_move.is_some(), "no re-verification ran");
    assert!(backend.pushed);
    assert_eq!(backend.pushed_commit_sha.as_deref(), Some("candidate-sha"));
    assert_eq!(
        report
            .publication_intent
            .target
            .publication_base_sha
            .as_deref(),
        Some("verified-base")
    );
    assert_eq!(
        report.publication_intent.target.publication_base_behind_by,
        Some(0)
    );

    // Once the PR head itself moved, the target moved: re-verification runs.
    let mut backend = moved_target_backend(HomeboyGateStatus::Failed, "tests failed");
    backend.publication_head_sha = Some("someone-else-pushed".to_string());
    backend.publication_base_behind_by = Some(1);
    let mut options = durable_options();
    options.head = Some("pr-branch".to_string());
    finalize_pr_with_backend(options, &mut backend).expect_err("red re-verification refuses");
    assert!(backend.target_move.is_none(), "re-verification ran");
    assert!(!backend.pushed);
}

/// #20405: a moved PR head whose distance from the gated base cannot be
/// measured refuses publication with a typed, retryable blocker instead of
/// re-verifying onto the base branch.
#[test]
fn unobservable_pr_head_refuses_instead_of_publishing_onto_the_base_branch() {
    let mut backend = moved_target_backend(HomeboyGateStatus::Passed, "ok");
    backend.publication_head_sha = Some("someone-else-pushed".to_string());
    let mut options = durable_options();
    options.head = Some("pr-branch".to_string());
    let error = finalize_pr_with_backend(options, &mut backend)
        .expect_err("an unobservable PR head refuses publication");
    assert_eq!(
        crate::agent_task_service::CookDeliveryBlockerCode::of_error(&error),
        Some(crate::agent_task_service::CookDeliveryBlockerCode::Environment)
    );
    assert_eq!(error.retryable, Some(true));
    assert_eq!(error.details["publication_target"]["branch"], "pr-branch");
    assert_eq!(backend.reconcile_calls, 0);
    assert!(!backend.pushed && !backend.created);
}

#[test]
fn durable_finalization_requires_successful_provider_run_and_proof() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
        gate_proof: Some(successful_gate_proof()),
        ..Default::default()
    };
    let mut finalization_options = options();
    finalization_options.manual_finalization = false;
    finalization_options.review_dossier.ai_assistance.model = "caller model".to_string();
    let report = finalize_pr_with_backend(finalization_options, &mut backend)
        .expect("successful run finalizes");
    assert_eq!(report.review_dossier.ai_assistance.model, "caller model");

    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(AgentTaskPrDurableRun::default()),
        ..Default::default()
    };
    let mut queued_options = options();
    queued_options.manual_finalization = false;
    assert!(finalize_pr_with_backend(queued_options, &mut backend).is_err());

    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
        ..Default::default()
    };
    let mut proofless_options = options();
    proofless_options.manual_finalization = false;
    assert!(finalize_pr_with_backend(proofless_options, &mut backend).is_err());

    let mut mismatched = successful_gate_proof();
    mismatched.run_id = "unrelated-successful-run".to_string();
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
        gate_proof: Some(mismatched),
        ..Default::default()
    };
    let mut mismatched_options = options();
    mismatched_options.manual_finalization = false;
    assert!(finalize_pr_with_backend(mismatched_options, &mut backend).is_err());

    let mut failed = successful_lifecycle("openai/gpt-5.6-terra");
    failed.lifecycle.execution.state = RunExecutionState::Failed;
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(failed),
        ..Default::default()
    };
    let mut failed_options = options();
    failed_options.manual_finalization = false;
    assert!(finalize_pr_with_backend(failed_options, &mut backend).is_err());

    let mut manual_options = options();
    manual_options.review_dossier.ai_assistance.model = "unknown".to_string();
    assert!(finalize_pr_with_backend(
        manual_options,
        &mut MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            ..Default::default()
        }
    )
    .is_ok());
}

#[test]
fn failed_gate_draft_requires_explicit_mode_and_preserves_proof_bindings() {
    let mut proof = successful_gate_proof();
    proof.promotion.status =
        crate::agent_task_promotion::AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed);
    proof.promotion.changed_files = vec!["src/lib.rs".into()];
    proof.promotion.deterministic_gates[0].status =
        crate::agent_task_gate::AgentTaskGateStatus::Failed;
    let mut request = options();
    request.manual_finalization = false;
    request.draft_pr = true;
    assert!(super::validate_gate_proof_binding(&proof, &request).is_err());
    request.gate_failed_draft = true;
    super::validate_gate_proof_binding(&proof, &request).unwrap();
    proof.promotion.source.run_id = Some("other-run".into());
    assert!(super::validate_gate_proof_binding(&proof, &request).is_err());
    proof.promotion.source.run_id = Some(proof.run_id.clone());
    proof.promotion.target.path = Some("other-target".into());
    assert!(super::validate_gate_proof_binding(&proof, &request).is_err());
}

#[test]
fn durable_finalization_discloses_terminal_successful_model_after_rotation() {
    for (producing_backend, producing_model) in [
        ("pi", "openai/gpt-5.6-terra"),
        ("claude-code", "anthropic/claude-sonnet-4"),
    ] {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            lifecycle: Some(rotated_lifecycle(
                "pi",
                "openai/gpt-5.6-sol",
                producing_backend,
                producing_model,
            )),
            gate_proof: Some(successful_gate_proof()),
            ..Default::default()
        };
        let mut finalization_options = options();
        finalization_options.manual_finalization = false;

        let report = finalize_pr_with_backend(finalization_options, &mut backend)
            .expect("successful rotated run finalizes");

        assert_eq!(
            report.review_dossier.ai_assistance.model, "GPT-5.5",
            "{producing_backend}"
        );
    }
}

#[test]
fn durable_finalization_accepts_fingerprinted_candidate_from_successful_fallback() {
    let mut lifecycle = successful_lifecycle("openai/gpt-5.6-terra");
    lifecycle.provider_runtime = vec![
        ProviderRuntimeLifecycle {
            task_id: "task".to_string(),
            backend: "quota-exhausted-provider".to_string(),
            state: ProviderRuntimeState::Failed,
            stream_uri: None,
            external_runtime_ids: Vec::new(),
            metadata: json!({ "failure": "quota_exhausted", "model": "openai/gpt-5.6-sol" }),
        },
        ProviderRuntimeLifecycle {
            task_id: "account-fallback".to_string(),
            backend: "account-unavailable-provider".to_string(),
            state: ProviderRuntimeState::Failed,
            stream_uri: None,
            external_runtime_ids: Vec::new(),
            metadata: json!({ "failure": "account_unavailable", "model": "openai/gpt-5.6-sol" }),
        },
        ProviderRuntimeLifecycle {
            task_id: "task".to_string(),
            backend: "fallback-provider".to_string(),
            state: ProviderRuntimeState::Succeeded,
            stream_uri: None,
            external_runtime_ids: Vec::new(),
            metadata: json!({ "model": "openai/gpt-5.6-terra" }),
        },
    ];
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(lifecycle.clone()),
        gate_proof: Some(successful_gate_proof()),
        ..Default::default()
    };
    let mut finalization_options = options();
    finalization_options.manual_finalization = false;

    finalize_pr_with_backend(finalization_options, &mut backend)
        .expect("successful fallback candidate finalizes");

    let mut unbound_candidate = successful_gate_proof();
    unbound_candidate.promotion.source.task_id = "other-task".to_string();
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(lifecycle),
        gate_proof: Some(unbound_candidate),
        ..Default::default()
    };
    let mut finalization_options = options();
    finalization_options.manual_finalization = false;
    assert!(finalize_pr_with_backend(finalization_options, &mut backend).is_err());
}

#[test]
fn finalization_keeps_internal_durable_refs_for_operators_but_not_reviewers() {
    let internal_ref = "homeboy://agent-task/run/run-9568/artifacts#task=cook&artifact=patch";
    let reviewer_ref = "https://github.com/Extra-Chill/homeboy/issues/9568";

    let mut durable_options = options();
    durable_options.manual_finalization = false;
    durable_options.changed_files = vec!["src/lib.rs".to_string()];
    durable_options.evidence.source_refs = vec![reviewer_ref.to_string()];
    durable_options.evidence.artifact_refs =
        vec![internal_ref.to_string(), reviewer_ref.to_string()];
    durable_options.review_dossier.evidence.push(
        crate::agent_task_review_dossier::AgentTaskReviewEvidence {
            summary: "Hydrated durable artifact".to_string(),
            url: Some(internal_ref.to_string()),
        },
    );
    let mut durable_gate_proof = successful_gate_proof();
    durable_gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
    let mut durable_backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
        gate_proof: Some(durable_gate_proof),
        ..Default::default()
    };
    let durable_report = finalize_pr_with_backend(durable_options, &mut durable_backend)
        .expect("durable finalization succeeds");

    let mut manual_options = options();
    manual_options.evidence.source_refs = vec![reviewer_ref.to_string()];
    manual_options.evidence.artifact_refs.clear();
    manual_options.review_dossier.evidence.push(
        crate::agent_task_review_dossier::AgentTaskReviewEvidence {
            summary: "Operator-supplied reviewer evidence".to_string(),
            url: Some(reviewer_ref.to_string()),
        },
    );
    manual_options.review_dossier.evidence.push(
        crate::agent_task_review_dossier::AgentTaskReviewEvidence {
            summary: "Hydrated source-run artifact".to_string(),
            url: Some(internal_ref.to_string()),
        },
    );
    let mut manual_backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };
    let manual_report = finalize_pr_with_backend(manual_options, &mut manual_backend)
        .expect("manual finalization succeeds");

    assert!(durable_report
        .evidence
        .artifact_refs
        .contains(&internal_ref.to_string()));
    // The task source ref is a PR relationship, not a restated evidence bullet.
    assert!(!durable_backend.last_body.contains("source_refs"));
    assert!(durable_report
        .publication_intent
        .artifact_refs
        .contains(&internal_ref.to_string()));
    assert!(manual_report.evidence.artifact_refs.is_empty());
    assert!(manual_report.publication_intent.artifact_refs.is_empty());

    for (report, body) in [
        (&durable_report, &durable_backend.last_body),
        (&manual_report, &manual_backend.last_body),
    ] {
        assert!(report
            .review_dossier
            .evidence
            .iter()
            .any(|evidence| evidence.url.as_deref() == Some(reviewer_ref)));
        assert!(!report.review_dossier.evidence.iter().any(|evidence| {
            evidence
                .url
                .as_deref()
                .is_some_and(|url| url.starts_with("homeboy://"))
        }));
        assert!(body.contains(reviewer_ref));
        assert!(!body.contains(internal_ref));
    }
}

#[test]
fn durable_finalization_accepts_only_authenticated_pre_provider_candidate_adoption_recovery() {
    let recovery_lifecycle = terminal_run(RunExecutionState::Cancelled, Vec::new());
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(recovery_lifecycle.clone()),
        gate_proof: Some({
            let mut proof = pre_provider_adoption_gate_proof();
            proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
            proof
        }),
        ..Default::default()
    };
    let mut finalization_options = options();
    finalization_options.manual_finalization = false;
    finalization_options.changed_files = vec!["src/lib.rs".to_string()];
    let report = finalize_pr_with_backend(finalization_options, &mut backend)
        .expect("authenticated recovery publishes");
    assert_eq!(report.status.as_str(), "review_ready");
    assert_eq!(report.review_dossier.ai_assistance.model, "GPT-5.5");
    assert!(backend.committed && backend.pushed && backend.created);

    let mut failed_recovery_lifecycle = recovery_lifecycle.clone();
    failed_recovery_lifecycle.lifecycle.execution.state = RunExecutionState::Failed;
    failed_recovery_lifecycle
        .provider_runtime
        .push(ProviderRuntimeLifecycle {
            task_id: "task".to_string(),
            backend: "pi".to_string(),
            state: ProviderRuntimeState::Succeeded,
            stream_uri: None,
            external_runtime_ids: Vec::new(),
            metadata: json!({ "evidence_source": "canonical_executor_outcome" }),
        });
    let mut failed_backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(failed_recovery_lifecycle.clone()),
        gate_proof: Some({
            let mut proof = pre_provider_adoption_gate_proof();
            proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
            proof
        }),
        ..Default::default()
    };
    let mut failed_finalization_options = options();
    failed_finalization_options.manual_finalization = false;
    failed_finalization_options.changed_files = vec!["src/lib.rs".to_string()];
    let failed_report = finalize_pr_with_backend(failed_finalization_options, &mut failed_backend)
        .expect("authenticated failed transport recovery publishes");
    assert_eq!(failed_report.status.as_str(), "review_ready");
    assert!(failed_backend.committed && failed_backend.pushed && failed_backend.created);

    let rejected = |lifecycle: AgentTaskPrDurableRun, gate_proof: AgentTaskPrDurableGateProof| {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            lifecycle: Some(lifecycle),
            gate_proof: Some(gate_proof),
            ..Default::default()
        };
        let mut finalization_options = options();
        finalization_options.manual_finalization = false;
        let error = finalize_pr_with_backend(finalization_options, &mut backend)
            .expect_err("unsafe recovery is blocked");
        assert!(error.message.contains("publication refused:"));
        assert!(!backend.committed && !backend.pushed && !backend.created);
    };

    rejected(failed_recovery_lifecycle.clone(), successful_gate_proof());

    let mut provider_executed = failed_recovery_lifecycle.clone();
    provider_executed
        .provider_runtime
        .push(ProviderRuntimeLifecycle {
            task_id: "task".to_string(),
            backend: "provider".to_string(),
            state: ProviderRuntimeState::Cancelled,
            stream_uri: None,
            external_runtime_ids: vec![ExternalRuntimeId {
                kind: "provider_run_id".to_string(),
                value: "provider-actual-run".to_string(),
                provider: Some("provider".to_string()),
                url: None,
            }],
            metadata: serde_json::Value::Null,
        });
    rejected(provider_executed, pre_provider_adoption_gate_proof());

    let mut legacy = pre_provider_adoption_gate_proof();
    legacy.promotion.provenance["adoption"]["recovery"] = serde_json::Value::Null;
    rejected(failed_recovery_lifecycle.clone(), legacy);

    let mut mismatched = pre_provider_adoption_gate_proof();
    mismatched.promotion.provenance["adoption"]["source_run_id"] = json!("other-run");
    rejected(failed_recovery_lifecycle.clone(), mismatched);

    let mut unbound_candidate = pre_provider_adoption_gate_proof();
    unbound_candidate.promotion.provenance["candidate"] = serde_json::Value::Null;
    rejected(failed_recovery_lifecycle.clone(), unbound_candidate);

    let mut mismatched_head = pre_provider_adoption_gate_proof();
    mismatched_head.promotion.provenance["candidate"]["fingerprint"]["head"] =
        json!("0000000000000000000000000000000000000000");
    rejected(failed_recovery_lifecycle.clone(), mismatched_head);

    let mut missing_head = pre_provider_adoption_gate_proof();
    missing_head.promotion.provenance["candidate"]["fingerprint"]["head"] = json!("");
    rejected(failed_recovery_lifecycle.clone(), missing_head);

    let mut non_green = pre_provider_adoption_gate_proof();
    fail_gate(&mut non_green);
    rejected(failed_recovery_lifecycle, non_green);
}

#[test]
fn durable_finalization_accepts_only_authenticated_external_candidate_adoption() {
    let partial_lifecycle = terminal_run(RunExecutionState::PartialFailure, Vec::new());
    let finalize = |gate_proof: AgentTaskPrDurableGateProof| {
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            lifecycle: Some(partial_lifecycle.clone()),
            gate_proof: Some(gate_proof),
            ..Default::default()
        };
        let mut finalization_options = options();
        finalization_options.manual_finalization = false;
        finalization_options.changed_files = vec!["src/lib.rs".to_string()];
        let report = finalize_pr_with_backend(finalization_options, &mut backend);
        (report, backend)
    };

    let mut accepted_proof = external_adoption_gate_proof();
    accepted_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
    let (report, backend) = finalize(accepted_proof);
    assert_eq!(
        report
            .expect("authenticated adoption publishes")
            .status
            .as_str(),
        "review_ready"
    );
    assert!(backend.committed && backend.pushed && backend.created);

    let mut abbreviated_proof = external_adoption_gate_proof();
    abbreviated_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
    abbreviated_proof.promotion.provenance["adoption"]["candidate_ref"] = json!("7f76933ef");
    let (report, backend) = finalize(abbreviated_proof);
    assert_eq!(
        report
            .expect("fingerprinted abbreviated candidate publishes")
            .status
            .as_str(),
        "review_ready"
    );
    assert!(backend.committed && backend.pushed && backend.created);

    let rejected = |proof: AgentTaskPrDurableGateProof| {
        let (result, backend) = finalize(proof);
        assert!(result.is_err());
        assert!(!backend.committed && !backend.pushed && !backend.created);
    };

    rejected(successful_gate_proof());

    let mut missing_candidate = external_adoption_gate_proof();
    missing_candidate.promotion.provenance["candidate"] = serde_json::Value::Null;
    rejected(missing_candidate);

    let mut mismatched_candidate = external_adoption_gate_proof();
    mismatched_candidate.promotion.provenance["candidate"]["fingerprint"]["head"] =
        json!("0000000000000000000000000000000000000000");
    rejected(mismatched_candidate);

    let mut non_prefix_candidate = external_adoption_gate_proof();
    non_prefix_candidate.promotion.provenance["adoption"]["candidate_ref"] = json!("7f76933e0");
    rejected(non_prefix_candidate);

    let mut mismatched_source = external_adoption_gate_proof();
    mismatched_source.promotion.provenance["adoption"]["source_run_id"] = json!("other-run");
    rejected(mismatched_source);

    let mut missing_commit_binding = external_adoption_gate_proof();
    missing_commit_binding.promotion.provenance["commit_range"] = json!("base..other");
    rejected(missing_commit_binding);

    let mut non_green = external_adoption_gate_proof();
    fail_gate(&mut non_green);
    rejected(non_green);
}

#[test]
fn durable_finalization_publishes_clean_synced_recovered_candidate() {
    let mut gate_proof = successful_gate_proof();
    gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
    let mut backend = MockBackend {
        lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
        gate_proof: Some(gate_proof),
        ..Default::default()
    };
    let mut finalization_options = options();
    finalization_options.manual_finalization = false;
    finalization_options.component_id = Some("admitted-component".to_string());
    finalization_options.changed_files = vec!["src/lib.rs".to_string()];

    let report = finalize_pr_with_backend(finalization_options, &mut backend)
        .expect("clean synced candidate publishes");

    assert_eq!(report.status.as_str(), "review_ready");
    assert_eq!(report.changed_files, vec!["src/lib.rs"]);
    assert!(backend.committed && backend.pushed);
    assert!(backend.created);
}

/// #19702: a durable candidate publishes by commit to its requested head, so
/// the worktree's checkout (detached by an operator inspection, or another
/// branch) does not block it. Without a candidate or head to publish, a
/// detached worktree names the `worktree_detached` recovery.
#[test]
fn durable_publication_owns_its_head_whatever_the_worktree_checkout() {
    for checkout in ["HEAD", "main"] {
        let mut gate_proof = successful_gate_proof();
        gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
        let mut backend = MockBackend {
            branch: checkout.to_string(),
            lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
            gate_proof: Some(gate_proof),
            ..Default::default()
        };
        let mut finalization_options = options();
        finalization_options.manual_finalization = false;
        finalization_options.head = Some("fix/issue-19702-homeboy".to_string());
        finalization_options.changed_files = vec!["src/lib.rs".to_string()];

        let report = finalize_pr_with_backend(finalization_options, &mut backend)
            .expect("durable candidate publishes from a detached worktree");

        assert_eq!(report.status.as_str(), "review_ready", "{checkout}");
        assert_eq!(
            report.finalization_outcome.head, "fix/issue-19702-homeboy",
            "{checkout}"
        );
        assert!(backend.pushed && backend.created, "{checkout}");
    }

    let mut backend = MockBackend {
        branch: "HEAD".to_string(),
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };
    let error = finalize_pr_with_backend(options(), &mut backend).expect_err("detached");
    assert!(
        error.message.contains("worktree_detached"),
        "{}",
        error.message
    );
    assert_eq!(error.details["recovery"], "worktree_detached");
    assert!(!backend.committed && !backend.pushed);
}

#[test]
fn durable_finalization_accepts_succeeded_generic_executor_outcome_once() {
    let mut gate_proof = successful_gate_proof();
    gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(generic_executor_lifecycle(
            ProviderRuntimeState::Succeeded,
            "openai/gpt-5.6-terra",
        )),
        gate_proof: Some(gate_proof),
        ..Default::default()
    };
    let mut finalization_options = options();
    finalization_options.manual_finalization = false;
    finalization_options.component_id = Some("admitted-component".to_string());
    finalization_options.changed_files = vec!["src/lib.rs".to_string()];

    let report = finalize_pr_with_backend(finalization_options, &mut backend)
        .expect("succeeded generic executor outcome finalizes");

    assert_eq!(report.pr_action, "created");
    assert!(backend.committed && backend.pushed && backend.created);
    assert_eq!(backend.create_calls, 1);
    assert_eq!(
        backend.component_ids,
        vec![
            Some("admitted-component".to_string()),
            Some("admitted-component".to_string()),
        ]
    );
    assert_eq!(
        report.evidence.lifecycle.as_ref().unwrap().provider_runtime[0].metadata["evidence_source"],
        "canonical_executor_outcome"
    );
    assert!(
        report.evidence.lifecycle.as_ref().unwrap().provider_runtime[0]
            .external_runtime_ids
            .is_empty()
    );
}

#[test]
fn durable_finalization_publishes_green_candidate_despite_failed_runtime_history() {
    let failed_attempt = ProviderRuntimeLifecycle {
        task_id: "task".to_string(),
        backend: "lab".to_string(),
        state: ProviderRuntimeState::Failed,
        stream_uri: None,
        external_runtime_ids: Vec::new(),
        metadata: json!({
            "evidence_source": "durable_provider_execution",
            "attempt": 0,
            "model": "openai/gpt-5.6-terra"
        }),
    };
    // A successful retry after a failed attempt.
    let mut retried = successful_lifecycle("openai/gpt-5.6-terra");
    retried.provider_runtime.insert(0, failed_attempt);
    // Recording green delivery advances execution to Succeeded while the
    // runtime that produced the candidate stays Failed (it timed out after
    // producing it). The candidate and its bound gate receipts authorize
    // publication on their own.
    let mut timed_out = successful_lifecycle("sample-provider/cook-heavy");
    timed_out.provider_runtime[0].state = ProviderRuntimeState::Failed;
    // An authenticated all-successful provider recovery stays eligible.
    let mut partial = successful_lifecycle("openai/gpt-5.6-terra");
    partial.lifecycle.execution.state = RunExecutionState::PartialFailure;
    partial.provider_runtime[0].metadata["evidence_source"] = json!("durable_provider_execution");

    for (case, lifecycle) in [
        ("retry", retried),
        ("timed out producer", timed_out),
        ("partial recovery", partial),
    ] {
        let mut gate_proof = successful_gate_proof();
        gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            lifecycle: Some(lifecycle),
            gate_proof: Some(gate_proof),
            ..Default::default()
        };
        let mut finalization_options = options();
        finalization_options.manual_finalization = false;
        finalization_options.changed_files = vec!["src/lib.rs".to_string()];

        let report = finalize_pr_with_backend(finalization_options, &mut backend).expect(case);

        assert_eq!(report.status.as_str(), "review_ready", "{case}");
        assert!(backend.pushed && backend.created, "{case}");
    }
}

#[test]
fn durable_finalization_rejects_red_gates_when_latest_producer_failed() {
    let mut gate_proof = successful_gate_proof();
    gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
    fail_gate(&mut gate_proof);
    let mut lifecycle = successful_lifecycle("openai/gpt-5.6-terra");
    lifecycle.provider_runtime.push(ProviderRuntimeLifecycle {
        task_id: "task".to_string(),
        backend: "lab".to_string(),
        state: ProviderRuntimeState::Failed,
        stream_uri: None,
        external_runtime_ids: Vec::new(),
        metadata: json!({
            "evidence_source": "durable_provider_execution",
            "attempt": 1,
            "model": "openai/gpt-5.6-terra"
        }),
    });
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        lifecycle: Some(lifecycle),
        gate_proof: Some(gate_proof),
        ..Default::default()
    };
    let mut finalization_options = options();
    finalization_options.manual_finalization = false;
    finalization_options.changed_files = vec!["src/lib.rs".to_string()];

    assert!(finalize_pr_with_backend(finalization_options, &mut backend).is_err());
    assert!(!backend.created && !backend.committed && !backend.pushed);
}

#[test]
fn durable_finalization_recovers_served_model_and_refuses_inherited_gate() {
    // A gate the base also fails does not verify the candidate (#19943).
    for (inherited_gate, served_model, refusal) in [
        (false, Some("gpt-6.1-sol"), None),
        (true, Some("gpt-6.1-sol"), Some("gates are not green")),
        (false, None, None),
    ] {
        let mut gate_proof = successful_gate_proof();
        gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
        if inherited_gate {
            let mut inherited =
                serde_json::to_value(&gate_proof.promotion.deterministic_gates[0]).unwrap();
            inherited["id"] = json!("inherited");
            inherited["status"] = json!("accepted_inherited_failure");
            inherited["exit_code"] = json!(1);
            inherited["failure_evidence"] = json!({
                "classification": "candidate_code", "summary": "baseline failure",
                "command": "cargo test", "exit_code": 1, "agent_feedback": "inherited"
            });
            inherited["baseline_comparison"] = json!({
                "base_ref": "main", "exit_code": 1, "failure_fingerprint": "same",
                "matches_candidate_failure": true, "result": "baseline_red"
            });
            gate_proof
                .promotion
                .deterministic_gates
                .push(serde_json::from_value(inherited).unwrap());
            let mut normalized = gate_proof.promotion.gate_results[0].clone();
            normalized.id = "inherited".to_string();
            normalized.status = HomeboyGateStatus::AcceptedInheritedFailure;
            gate_proof.promotion.gate_results.push(normalized);
        }
        let mut lifecycle = successful_lifecycle("");
        lifecycle.lifecycle.execution.state = RunExecutionState::CandidateRecoverable;
        lifecycle.provider_runtime[0].state = ProviderRuntimeState::Failed;
        lifecycle.provider_runtime[0].metadata =
            json!({ "served_models": served_model.into_iter().collect::<Vec<_>>() });
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            lifecycle: Some(lifecycle),
            gate_proof: Some(gate_proof),
            ..Default::default()
        };
        let mut finalization_options = options();
        finalization_options.manual_finalization = false;
        finalization_options.changed_files = vec!["src/lib.rs".to_string()];
        let result = finalize_pr_with_backend(finalization_options, &mut backend);
        if let Some(reason) = refusal {
            let error = result.expect_err("unsafe recovery refused");
            assert!(error.message.contains(reason), "{}", error.message);
            assert!(!backend.committed && !backend.pushed && !backend.created);
        } else {
            let report = result.expect("green gates with served model publish");
            assert_eq!(report.review_dossier.ai_assistance.model, "GPT-5.5");
            assert!(backend.created);
        }
    }
}

#[test]
fn durable_finalization_rejects_model_less_terminal_record_without_mutation() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let plan = AgentTaskPlan::new(
            "obsolete-generic-plan",
            vec![durable_task("task", "pi", Some("openai/gpt-5.6-terra"))],
        );
        let aggregate = AgentTaskAggregate {
            schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: plan.plan_id.clone(),
            totals: AgentTaskAggregateTotals {
                succeeded: 1,
                ..Default::default()
            },
            outcomes: vec![durable_succeeded_outcome("task", serde_json::Value::Null)],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: AgentTaskQueueStatus::default(),
        };
        let record = crate::agent_task_lifecycle::record_completed_run(
            &plan,
            &aggregate,
            Some("model-less-terminal-record"),
        )
        .expect("terminal record");
        crate::agent_task_lifecycle::rewrite_record_for_test(&record.run_id, |record| {
            record.tasks.clear();
        })
        .expect("obsolete record persisted");
        let before = crate::agent_task_lifecycle::reconcile_status(&record.run_id)
            .expect("obsolete record loads");
        assert!(before.provider_runtime().is_empty());

        let mut backend = MockBackend {
            hydrate_run_id: Some(record.run_id.clone()),
            gate_proof: Some(successful_gate_proof()),
            ..Default::default()
        };
        let mut finalization_options = options();
        finalization_options.run_id = record.run_id.clone();
        finalization_options.manual_finalization = false;

        let error = super::finalize_pr_with_backend(
            finalization_options,
            &mut backend,
            &ambient_store().unwrap(),
        )
        .expect_err("model-less terminal record is rejected");
        let after = crate::agent_task_lifecycle::reconcile_status(&record.run_id)
            .expect("obsolete record remains readable");

        assert_eq!(
            error.code,
            homeboy_core::ErrorCode::ValidationInvalidArgument
        );
        assert_eq!(before, after);
        assert!(!backend.committed);
        assert!(!backend.pushed);
        assert!(!backend.created);
    });
}

#[test]
fn durable_finalization_accepts_native_and_generic_evidence_but_omits_skipped_work() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let run_id = "mixed-executor-evidence";
        let plan = AgentTaskPlan::new(
            "mixed-executor-plan",
            vec![
                durable_task("native", "native-executor", Some("native-model")),
                durable_task("generic", "pi", Some("openai/gpt-5.6-terra")),
                durable_task("skipped", "pi", None),
            ],
        );
        let aggregate = AgentTaskAggregate {
            schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: plan.plan_id.clone(),
            totals: AgentTaskAggregateTotals {
                succeeded: 2,
                skipped: 1,
                ..Default::default()
            },
            outcomes: vec![
                durable_succeeded_outcome(
                    "native",
                    json!({
                        "provider": "native-executor",
                        "provider_run_id": "native-run-123",
                        "model": "native-model",
                    }),
                ),
                durable_succeeded_outcome("generic", serde_json::Value::Null),
            ],
            events: vec![AgentTaskProgressEvent {
                task_id: "skipped".to_string(),
                state: ControlPlaneState::Skipped,
                attempt: 1,
                message: Some("not applicable".to_string()),
            }],
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: AgentTaskQueueStatus::default(),
        };
        let record =
            crate::agent_task_lifecycle::record_completed_run(&plan, &aggregate, Some(run_id))
                .expect("durable aggregate recorded");
        let runtimes = &record.provider_runtime();

        assert_eq!(
            record.state(),
            homeboy_lifecycle_contract::RunExecutionState::Succeeded
        );
        assert_eq!(runtimes.len(), 2);
        assert_eq!(runtimes[0].external_runtime_ids[0].value, "native-run-123");
        assert_eq!(runtimes[1].backend, "pi");
        assert_eq!(
            runtimes[1].metadata["evidence_source"],
            "canonical_executor_outcome"
        );
        assert!(runtimes.iter().all(|runtime| runtime.task_id != "skipped"));
        assert_eq!(record.artifact_refs[0].kind, "patch");

        let mut gate_proof = successful_gate_proof();
        gate_proof.run_id = run_id.to_string();
        gate_proof.promotion.source.run_id = Some(run_id.to_string());
        gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
        let mut backend = MockBackend {
            changed_files: vec!["src/lib.rs".to_string()],
            lifecycle: Some(AgentTaskPrDurableRun::from_record(&record)),
            gate_proof: Some(gate_proof),
            ..Default::default()
        };
        let mut finalization_options = options();
        finalization_options.run_id = run_id.to_string();
        finalization_options.manual_finalization = false;
        finalization_options.changed_files = vec!["src/lib.rs".to_string()];

        let report = super::finalize_pr_with_backend(
            finalization_options.clone(),
            &mut backend,
            &ambient_store().unwrap(),
        )
        .expect("mixed durable evidence finalizes");
        assert_eq!(report.pr_action, "created");
        assert_eq!(backend.create_calls, 1);

        backend.existing_pr = Some(AgentTaskPrRef {
            number: 123,
            url: "https://github.com/Extra-Chill/homeboy/pull/123".to_string(),
            is_draft: false,
        });
        let repeated = super::finalize_pr_with_backend(
            finalization_options,
            &mut backend,
            &ambient_store().unwrap(),
        )
        .expect("existing PR is reused");
        assert_eq!(repeated.pr_action, "updated");
        assert_eq!(backend.create_calls, 1);
        assert!(backend.updated);
    });
}

fn real_git_finalization_options(
    path: &std::path::Path,
    changed_files: Vec<String>,
) -> AgentTaskPrFinalizationOptions {
    let mut options = options();
    options.path = path.display().to_string();
    options.manual_finalization = false;
    options.changed_files = changed_files;
    options.evidence.source_refs =
        vec!["https://github.com/Extra-Chill/homeboy/issues/8058".to_string()];
    options
}

fn real_git_backend(
    path: &std::path::Path,
    candidate: crate::agent_task_promotion::AgentTaskPromotionCandidate,
) -> MockBackend {
    let mut gate_proof = successful_gate_proof();
    gate_proof.promotion.target.path = Some(path.display().to_string());
    let crate::agent_task_promotion::AgentTaskPromotionCandidate::Git { fingerprint } = &candidate
    else {
        unreachable!("test candidate is Git")
    };
    gate_proof.promotion.changed_files = fingerprint.changed_files.clone();
    MockBackend {
        lifecycle: Some(successful_lifecycle("openai/gpt-5.6-terra")),
        gate_proof: Some(gate_proof),
        ..Default::default()
    }
}

fn real_git_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        ["init"].as_slice(),
        ["config", "user.email", "test@example.com"].as_slice(),
        ["config", "user.name", "Test"].as_slice(),
    ] {
        homeboy_test_support::git::run(dir.path(), args);
    }
    std::fs::write(dir.path().join("base"), "base").unwrap();
    homeboy_test_support::git::run(dir.path(), &["add", "base"]);
    homeboy_test_support::git::run(dir.path(), &["commit", "-m", "base"]);
    dir
}

#[test]
fn evidence_additions_use_real_candidate_tree_not_worktree_or_deletions() {
    let repo = real_git_repo();
    let git = |args: &[&str]| {
        let output = homeboy_test_support::git::GitFixture::new(repo.path()).execute(args);
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    std::fs::create_dir(repo.path().join("evidence")).unwrap();
    std::fs::write(repo.path().join("evidence/old.md"), "old").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "old evidence"]);
    let base = git(&["rev-parse", "HEAD"]);
    std::fs::remove_file(repo.path().join("evidence/old.md")).unwrap();
    std::fs::write(repo.path().join("evidence/x.md"), "new").unwrap();
    git(&["add", "-A"]);
    let tree = git(&["write-tree"]);
    // Untracked notes are not part of the candidate being published.
    std::fs::write(repo.path().join("evidence/untracked.md"), "ignored").unwrap();
    let added = RealAgentTaskPrFinalizationBackend
        .added_candidate_paths(repo.path().to_str().unwrap(), &base, &tree)
        .unwrap();
    assert_eq!(added, vec!["evidence/x.md"]);
}

#[test]
fn changed_file_order_and_duplicates_are_normalized() {
    let repo = real_git_repo();
    std::fs::write(repo.path().join("a"), "a").unwrap();
    std::fs::write(repo.path().join("b"), "b").unwrap();
    let candidate =
        crate::agent_task_promotion::candidate_fingerprint(repo.path().to_str().unwrap()).unwrap();
    let mut backend = real_git_backend(repo.path(), candidate);
    let report = finalize_pr_with_backend(
        real_git_finalization_options(
            repo.path(),
            vec!["b".to_string(), "a".to_string(), "a".to_string()],
        ),
        &mut backend,
    )
    .expect("normalized changed files");
    assert_eq!(report.changed_files, vec!["a", "b"]);
    let mut mismatch = real_git_backend(
        repo.path(),
        crate::agent_task_promotion::candidate_fingerprint(repo.path().to_str().unwrap()).unwrap(),
    );
    assert!(finalize_pr_with_backend(
        real_git_finalization_options(repo.path(), vec!["a".to_string()]),
        &mut mismatch
    )
    .is_err());
}

/// A terminal durable run as the finalization backend hands it over.
fn terminal_run(
    state: RunExecutionState,
    provider_runtime: Vec<ProviderRuntimeLifecycle>,
) -> AgentTaskPrDurableRun {
    AgentTaskPrDurableRun {
        lifecycle: RunLifecycleRecord {
            execution: RunExecutionLifecycle {
                state,
                started_at: None,
                finished_at: Some("2026-01-01T00:00:00Z".to_string()),
                updated_at: None,
            },
            ..RunLifecycleRecord::default()
        },
        provider_runtime,
    }
}

pub(super) fn successful_lifecycle(model: &str) -> AgentTaskPrDurableRun {
    terminal_run(
        RunExecutionState::Succeeded,
        vec![ProviderRuntimeLifecycle {
            task_id: "task".to_string(),
            backend: "provider".to_string(),
            state: ProviderRuntimeState::Succeeded,
            stream_uri: None,
            external_runtime_ids: Vec::new(),
            metadata: json!({ "model": model }),
        }],
    )
}

fn rotated_lifecycle(
    attempted_backend: &str,
    attempted_model: &str,
    producing_backend: &str,
    producing_model: &str,
) -> AgentTaskPrDurableRun {
    let mut lifecycle = successful_lifecycle(producing_model);
    lifecycle.provider_runtime = vec![
        ProviderRuntimeLifecycle {
            task_id: "task".to_string(),
            backend: attempted_backend.to_string(),
            state: ProviderRuntimeState::Succeeded,
            stream_uri: None,
            external_runtime_ids: Vec::new(),
            metadata: json!({ "model": attempted_model }),
        },
        ProviderRuntimeLifecycle {
            task_id: "task".to_string(),
            backend: producing_backend.to_string(),
            state: ProviderRuntimeState::Succeeded,
            stream_uri: None,
            external_runtime_ids: Vec::new(),
            metadata: json!({ "model": producing_model }),
        },
    ];
    lifecycle
}

fn generic_executor_lifecycle(state: ProviderRuntimeState, model: &str) -> AgentTaskPrDurableRun {
    terminal_run(
        RunExecutionState::Succeeded,
        vec![ProviderRuntimeLifecycle {
            task_id: "task".to_string(),
            backend: "pi".to_string(),
            state,
            stream_uri: None,
            external_runtime_ids: Vec::new(),
            metadata: json!({
                "evidence_source": "canonical_executor_outcome",
                "executor": { "backend": "pi", "model": model },
                "model": model,
            }),
        }],
    )
}

fn durable_task(task_id: &str, backend: &str, model: Option<&str>) -> AgentTaskRequest {
    serde_json::from_value(json!({
        "task_id": task_id,
        "executor": { "backend": backend, "model": model },
        "instructions": "run",
    }))
    .expect("durable task")
}

fn durable_succeeded_outcome(task_id: &str, metadata: serde_json::Value) -> AgentTaskOutcome {
    AgentTaskOutcome {
        task_id: task_id.to_string(),
        status: AgentTaskOutcomeStatus::Succeeded,
        summary: Some("succeeded".to_string()),
        artifacts: vec![AgentTaskArtifact {
            schema: AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
            id: format!("{task_id}-patch"),
            kind: "patch".to_string(),
            name: None,
            label: None,
            role: None,
            semantic_key: None,
            path: Some(format!("/tmp/{task_id}.patch")),
            url: None,
            mime: None,
            size_bytes: None,
            sha256: None,
            metadata: serde_json::Value::Null,
        }],
        metadata,
        ..Default::default()
    }
}

pub(super) fn successful_gate_proof() -> AgentTaskPrDurableGateProof {
    AgentTaskPrDurableGateProof {
        run_id: "cook-3678".to_string(),
        promotion: serde_json::from_value(json!({
            "status": "applied", "source": { "kind": "aggregate", "task_id": "task", "run_id": "cook-3678" },
            "to_worktree": "worktree", "target": { "worktree": "worktree", "path": "/repo" },
            "candidate": { "base_sha": "base", "candidate_sha": "patch", "tree_sha": "tree" },
            "operator_notification": { "status": "completed", "message": "complete" },
            "provenance": {
                "candidate": {
                    "kind": "git",
                    "fingerprint": {
                        "schema": "homeboy/agent-task-candidate-fingerprint/v2",
                        "target_path": "/repo",
                        "head": "7f76933ef002d195ee1cc5bf21069e0f40b1c972",
                        "changed_files": ["src/lib.rs"],
                        "tree": "5f76933ef002d195ee1cc5bf21069e0f40b1c972"
                    }
                }
            },
            "deterministic_gates": [{ "id": "gate", "command": ["cargo", "test"], "status": "succeeded", "exit_code": 0 }],
            "gate_results": [{ "id": "gate", "name": "cargo test", "kind": "command", "status": "passed" }]
        })).expect("promotion proof"),
    }
}

/// Turn the proof's only gate red in its authoritative detailed report and in
/// the normalized result derived from it.
fn fail_gate(proof: &mut AgentTaskPrDurableGateProof) {
    let gate = &mut proof.promotion.deterministic_gates[0];
    gate.status = crate::agent_task_gate::AgentTaskGateStatus::Failed;
    gate.exit_code = 1;
    proof.promotion.gate_results[0].status = HomeboyGateStatus::Failed;
}

fn pre_provider_adoption_gate_proof() -> AgentTaskPrDurableGateProof {
    let mut proof = successful_gate_proof();
    proof.promotion.provenance = json!({
        "candidate": {
            "kind": "git",
            "fingerprint": {
                "head": "7f76933ef002d195ee1cc5bf21069e0f40b1c972"
            }
        },
        "adoption": {
            "source_run_id": "cook-3678",
            "candidate_ref": "7f76933ef002d195ee1cc5bf21069e0f40b1c972",
            "ai_model": "openai/gpt-5.6-sol",
            "recovery": {
                "schema": "homeboy/agent-task-candidate-adoption-recovery/v1",
                "reason": "pre_provider_transport_failure",
                "provider_executions_consumed": 0
            }
        }
    });
    proof
}

fn external_adoption_gate_proof() -> AgentTaskPrDurableGateProof {
    let mut proof = pre_provider_adoption_gate_proof();
    proof.promotion.provenance["adoption"]["recovery"] = serde_json::Value::Null;
    proof.promotion.provenance["change_source"] = json!("local_commits");
    proof.promotion.provenance["commit_range"] =
        json!("base..7f76933ef002d195ee1cc5bf21069e0f40b1c972");
    proof.promotion.provenance["commits"] =
        json!([{"sha": "7f76933ef002d195ee1cc5bf21069e0f40b1c972"}]);
    proof
}

#[test]
fn validates_publication_intent_contract() {
    let mut backend = MockBackend {
        changed_files: vec!["src/lib.rs".to_string()],
        ..Default::default()
    };
    let report = finalize_pr_with_backend(options(), &mut backend).expect("finalized");

    validate_publication_intent(&report.publication_intent).expect("intent is valid");

    let mut invalid = report.publication_intent;
    invalid.target.head = Some(String::new());
    let error = validate_publication_intent(&invalid).expect_err("missing head rejected");

    assert!(error.message.contains("target head ref"));
}

pub(super) fn options() -> AgentTaskPrFinalizationOptions {
    let gate_results = vec![AgentTaskGateResult {
        name: "focused project check".to_string(),
        status: "passed".to_string(),
        detail: Some("targeted".to_string()),
    }];
    let normalized_gate_results = gate_results
        .iter()
        .cloned()
        .map(HomeboyGateResult::from)
        .collect();

    AgentTaskPrFinalizationOptions {
        publish_mode: Default::default(),
        path: "/repo".to_string(),
        component_id: None,
        run_id: "cook-3678".to_string(),
        base: "main".to_string(),
        verified_base_sha: Some("verified-base".to_string()),
        head: None,
        published_head_sha: None,
        title: "Cook issue #3678".to_string(),
        cook_form_title: None,
        commit_message: "finalize cook loop PR plumbing".to_string(),
        gate_results,
        normalized_gate_results,

        changed_files: Vec::new(),
        evidence: AgentTaskPrEvidence {
            source_refs: vec!["https://github.com/Extra-Chill/homeboy/issues/3678".to_string()],
            artifact_refs: vec!["artifact://aggregate.json".to_string()],
            attempt_summary: "attempt 1 passed deterministic gates".to_string(),
            ai_tool: "Pi (GPT-5.5)".to_string(),
            ai_model: Some("GPT-5.5".to_string()),
            source_relationship: AgentTaskPrSourceRelationship::default(),
            verification: AgentTaskPrVerification::default(),
            runtime_guardrails: AgentTaskPrRuntimeGuardrails::default(),
            changed_public_contracts: Vec::new(),
            public_contract_evidence: None,
            lifecycle: None,
        },
        review_dossier: AgentTaskReviewDossier {
            schema: "homeboy/agent-task-review-dossier/v1".to_string(),
            summary: "Finalize a verified candidate.".to_string(),
            what_changed: vec!["Updates the finalization contract.".to_string()],
            how_to_test: vec![crate::agent_task_review_dossier::AgentTaskReviewTestStep {
                command: "cargo test agent_task_finalization".to_string(),
                expected: "passes".to_string(),
            }],
            evidence: Vec::new(),
            verified_commands: Vec::new(),
            cook_run: None,
            failed_gates: Vec::new(),
            inherited_failures: Vec::new(),
            self_review: None,
            changed_public_contracts: Vec::new(),
            public_contract_evidence: None,
            verified_base: None,
            ai_assistance: crate::agent_task_review_dossier::AgentTaskReviewAiAssistance {
                used: true,
                tool: "Homeboy (Pi (GPT-5.5))".to_string(),
                model: "GPT-5.5".to_string(),
                cook_seconds: None,
                contribution: String::new(),
            },
            source_relationships: Vec::new(),
            template_checks: Vec::new(),
            overrides: Vec::new(),
            out_of_scope_changes: Vec::new(),
            repro: None,
            delivery: Vec::new(),
            completion: None,
        },
        review_profile: crate::agent_task_review_dossier::default_profile(),
        manual_finalization: true,
        gate_failed_draft: false,
        reverification: None,
        reverification_skip: None,
        candidate: None,
        expected_candidate_tree: None,
        verified_candidate_tree: None,
        inherited_gate_evidence: None,
        protected_branches: vec![
            "main".to_string(),
            "master".to_string(),
            "trunk".to_string(),
        ],
        draft_pr: false,
        repository_integrity_evidence: None,
    }
}

#[test]
fn changed_files_mismatch_error_reports_a_bounded_path_diff() {
    let paths = |items: &[&str]| {
        items
            .iter()
            .map(|item| item.to_string())
            .collect::<Vec<_>>()
    };
    // Caller supplied a file the promotion did not, and omitted one it did;
    // and a stale-base promotion inflated well beyond the caller's PR diff.
    for (caller, expected, fragments) in [
        (
            paths(&["src/a.rs", "src/typo.rs"]),
            paths(&["src/a.rs", "src/b.rs"]),
            vec![
                "expected_count=2",
                "actual_count=2",
                "missing_from_caller=[src/b.rs]",
                "unexpected_from_caller=[src/typo.rs]",
            ],
        ),
        (
            paths(&["src/a.rs"]),
            (0..6).map(|index| format!("stale/f{index}.rs")).collect(),
            vec![
                "expected_count=6",
                "actual_count=1",
                "unexpected_from_caller=[src/a.rs]",
                "stale/f0.rs",
            ],
        ),
        (
            Vec::new(),
            (0..30).map(|index| format!("dir/f{index:02}.rs")).collect(),
            vec!["expected_count=30", "dir/f00.rs", "+10 more"],
        ),
    ] {
        let message = changed_files_mismatch_error("agent-task-1", &caller, &expected).message;
        for fragment in fragments
            .into_iter()
            .chain(["homeboy agent-task diagnose agent-task-1 --full"])
        {
            assert!(message.contains(fragment), "{fragment}: {message}");
        }
    }
}

/// #19730: the model a run actually executed is stored once, on its provider
/// executions. Tasks keep what was requested, handles keep only their
/// identity, and status and finalization both read the executed model through
/// the runtime the record derives.
#[test]
fn executed_model_is_stored_once_and_named_by_status_and_finalization() {
    struct Case {
        name: &'static str,
        requested: Option<&'static str>,
        executions: serde_json::Value,
        /// The model each stored execution names after the aggregate lands.
        stored_models: [Option<&'static str>; 2],
    }
    let executed = "openai/gpt-5.6-terra";
    let cases = [
        Case {
            name: "aggregate reroutes the requested model",
            requested: Some("openai/gpt-5.6-sol"),
            executions: json!([{ "key": "task:1", "task_id": "task", "attempt": 1,
                "backend": "pi", "state": "succeeded", "model": "openai/gpt-5.6-sol" }]),
            stored_models: [Some(executed), None],
        },
        Case {
            name: "no model was requested",
            requested: None,
            executions: json!([{ "key": "task:1", "task_id": "task", "attempt": 1,
                "backend": "pi", "state": "succeeded", "model": null }]),
            stored_models: [Some(executed), None],
        },
        Case {
            name: "a failed attempt keeps its own model",
            requested: Some("openai/gpt-5.6-sol"),
            executions: json!([
                { "key": "task:1", "task_id": "task", "attempt": 1,
                  "backend": "pi", "state": "failed", "model": "openai/failed-attempt" },
                { "key": "task:2", "task_id": "task", "attempt": 2,
                  "backend": "pi", "state": "succeeded", "model": null },
            ]),
            stored_models: [Some("openai/failed-attempt"), Some(executed)],
        },
    ];
    for case in cases {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = ambient_store().unwrap();
            let run_id = "executed-model-run";
            let plan = AgentTaskPlan::new(
                "executed-model-plan",
                vec![durable_task("task", "pi", case.requested)],
            );
            let aggregate = AgentTaskAggregate {
                schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
                plan_id: plan.plan_id.clone(),
                totals: AgentTaskAggregateTotals {
                    succeeded: 1,
                    ..Default::default()
                },
                outcomes: vec![durable_succeeded_outcome(
                    "task",
                    json!({
                        "model": executed,
                        "provider_handle": {
                            "task_id": "task", "backend": "pi", "run_id": "provider-run-1",
                            "metadata": { "provider_owned": true }
                        }
                    }),
                )],
                events: Vec::new(),
                artifact_lineage: Vec::new(),
                child_runs: Vec::new(),
                artifact_bindings: Vec::new(),
                queue: AgentTaskQueueStatus::default(),
            };
            store
                .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
                .unwrap();
            let mut running = store
                .mutate_record(run_id, |record| {
                    crate::agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
                    record.metadata["provider_executions"] = case.executions.clone();
                    true
                })
                .unwrap()
                .unwrap();
            crate::agent_task_lifecycle::record_aggregate_in_store(
                &store,
                &mut running,
                &plan,
                &aggregate,
            )
            .unwrap();

            // One stored copy: only the provider executions name what ran.
            let stored = serde_json::to_value(store.read_record(run_id).unwrap()).unwrap();
            assert_eq!(
                stored["tasks"][0]["model"].as_str(),
                case.requested,
                "{}",
                case.name
            );
            assert!(stored["provider_handles"][0]["metadata"]
                .get("model")
                .is_none());
            assert!(stored["lifecycle"].get("provider_runtime").is_none());
            let executions = stored["metadata"]["provider_executions"]
                .as_array()
                .unwrap();
            for (index, model) in case.stored_models.iter().enumerate() {
                assert_eq!(
                    executions.get(index).and_then(|e| e["model"].as_str()),
                    *model,
                    "{}",
                    case.name
                );
            }

            let status = crate::agent_task_lifecycle::status_in_store(&store, run_id).unwrap();
            let projected = crate::orchestration::project_record(&status, None, None).unwrap();
            let provider = projected.provider.expect("status names the provider");
            assert_eq!(provider.id, "pi", "{}", case.name);
            assert_eq!(provider.model.as_deref(), Some(executed), "{}", case.name);

            let mut gate_proof = successful_gate_proof();
            gate_proof.run_id = run_id.to_string();
            gate_proof.promotion.source.run_id = Some(run_id.to_string());
            gate_proof.promotion.changed_files = vec!["src/lib.rs".to_string()];
            let mut backend = MockBackend {
                changed_files: vec!["src/lib.rs".to_string()],
                hydrate_run_id: Some(run_id.to_string()),
                gate_proof: Some(gate_proof),
                ..Default::default()
            };
            let mut finalization_options = options();
            finalization_options.run_id = run_id.to_string();
            finalization_options.manual_finalization = false;
            finalization_options.changed_files = vec!["src/lib.rs".to_string()];
            let report =
                super::finalize_pr_with_backend(finalization_options, &mut backend, &store)
                    .expect(case.name);
            let runtime = report
                .evidence
                .lifecycle
                .clone()
                .expect("finalization evidence");
            let producing = runtime.provider_runtime.last().expect("executed runtime");
            assert_eq!(producing.backend, "pi", "{}", case.name);
            assert_eq!(producing.state, ProviderRuntimeState::Succeeded);
            assert_eq!(producing.metadata["model"], executed, "{}", case.name);
            // The published evidence keeps the lifecycle and runtime side by side.
            let evidence = serde_json::to_value(&report.evidence).unwrap();
            assert_eq!(evidence["lifecycle"]["execution"]["state"], "succeeded");
            assert_eq!(
                evidence["lifecycle"]["provider_runtime"]
                    .as_array()
                    .and_then(|runtime| runtime.last())
                    .map(|runtime| runtime["metadata"]["model"].clone()),
                Some(json!(executed)),
                "{}",
                case.name
            );
        });
    }
}

/// A multi-component Cook commits and publishes each changed linked worktree,
/// then links every PR, the primary included, in the declared merge order
/// (#20274).
#[test]
fn linked_components_publish_in_declared_merge_order() {
    use crate::agent_task_linked_components::{
        publish_linked_pull_requests, AgentTaskLinkedComponent, AgentTaskLinkedComponents,
        AgentTaskLinkedPrimary,
    };
    let (_guard, producer) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("linked-producer");
    let base_sha = homeboy_core::git::rev_parse(&producer, "HEAD").expect("base sha");
    homeboy_core::test_support::run_git_fixture_command(
        &producer,
        &["config", "user.name", "Homeboy Bot"],
    );
    homeboy_core::test_support::run_git_fixture_command(
        &producer,
        &["config", "user.email", "bot@example.test"],
    );
    std::fs::write(producer.join("contract.txt"), "v2\n").expect("change producer");
    let (_unchanged_guard, unchanged) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("linked-unchanged");
    let linked =
        |component: &str, path: &std::path::Path, base_sha: String| AgentTaskLinkedComponent {
            component: component.into(),
            handle: format!("{component}@fix-1"),
            path: path.display().to_string(),
            branch: "fix/1".into(),
            base: "main".into(),
            base_sha,
        };
    let unchanged_sha = homeboy_core::git::rev_parse(&unchanged, "HEAD").expect("unchanged sha");
    let components = AgentTaskLinkedComponents::new(
        "consumer",
        vec![
            linked("producer", &producer, base_sha.clone()),
            linked("docs", &unchanged, unchanged_sha),
        ],
    );
    let mut backend = MockBackend {
        existing_body: Some("Primary body".into()),
        ..Default::default()
    };

    let publication = publish_linked_pull_requests(
        &mut backend,
        &components,
        AgentTaskLinkedPrimary {
            path: "/work/consumer",
            pr: AgentTaskPrRef {
                number: 7,
                url: "https://github.com/Extra-Chill/consumer/pull/7".into(),
                is_draft: false,
            },
            title: "fix: change the contract",
        },
    )
    .expect("linked publication");

    let order: Vec<_> = publication
        .merge_order
        .iter()
        .map(|entry| {
            (
                entry.position,
                entry.component.as_str(),
                entry.status.as_str(),
            )
        })
        .collect();
    assert_eq!(
        order,
        [
            (1, "consumer", "primary"),
            (2, "producer", "created"),
            (3, "docs", "unchanged")
        ]
    );
    let head = homeboy_core::git::rev_parse(&producer, "HEAD").expect("head sha");
    assert_ne!(head, base_sha, "linked change committed");
    assert_eq!(backend.pushed_commit_sha.as_deref(), Some(head.as_str()));
    assert_eq!(
        backend.create_calls, 1,
        "unchanged component publishes nothing"
    );
    // The primary PR is rewritten last and names the linked PR in order.
    assert!(backend.last_body.starts_with("Primary body"));
    assert!(backend
        .last_body
        .contains("1. `consumer`: this pull request"));
    assert!(backend
        .last_body
        .contains("2. `producer`: https://github.com/Extra-Chill/homeboy/pull/123"));
    assert!(backend.last_body.contains("3. `docs`: no change"));
}
