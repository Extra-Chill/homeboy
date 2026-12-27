//! Resolve a published Cook's missing checkout without treating its old path as authority.

use crate::agent_task::WorkspaceEvidence;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use homeboy_core::git;
use homeboy_core::worktree_provider::{self, WorktreeProvisionIntent, WorktreeProvisionLifecycle};
use homeboy_core::{Error, Result};

use super::{AgentTaskCookRecipe, AgentTaskPlan};
use crate::agent_task_lifecycle::AgentTaskRunRecord;

pub(super) const BLOCKER: &str = "published_workspace_missing";

pub(super) struct PublishedWorkspace<'a> {
    pub recipe: &'a AgentTaskCookRecipe,
    pub pr: &'a str,
    pub publication: &'a AgentTaskRunRecord,
}

/// Whether retrying `plan` must rebuild a published Cook's missing controller
/// worktree. Unpublished and present workspaces keep the ordinary retry path.
pub(super) fn rebuilds_for_retry(
    store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    plan: &AgentTaskPlan,
) -> Result<bool> {
    let recipe =
        super::cook_recipe::CookRecipeStore::for_lifecycle_store(store).load_recipe(cook_id)?;
    let Some((pr, publication)) = super::cook_recovery::latest_published_attempt(store, &recipe)?
    else {
        return Ok(false);
    };
    Ok(PublishedWorkspace {
        recipe: &recipe,
        pr: &pr,
        publication: &publication,
    }
    .missing(plan))
}

fn rebuilt_workspace_root(plan: &AgentTaskPlan) -> Option<&str> {
    plan.metadata["cook_provision"]["published_workspace"]["root"]
        .as_str()
        .filter(|root| Path::new(root).is_dir())
}

/// Prefer an already rebuilt checkout, then the promoted checkout, over an
/// attempt's original root when binding review feedback to a workspace.
pub(super) fn review_workspace_root(
    record: &AgentTaskRunRecord,
    plan: &AgentTaskPlan,
) -> Result<Option<String>> {
    if let Some(root) = rebuilt_workspace_root(plan) {
        return Ok(Some(root.to_owned()));
    }
    Ok(
        super::persisted_promotion_from_record(&record.run_id, record)?.and_then(|report| {
            report.provenance["worktree_path"]
                .as_str()
                .map(str::to_owned)
        }),
    )
}

impl PublishedWorkspace<'_> {
    pub fn check(&self, plan: &AgentTaskPlan, live: bool) -> Result<()> {
        let Some((intent, source)) = self.resolve(plan)? else {
            return self.check_worktree_head(plan);
        };
        if live {
            self.check_head(&intent, &source)
                .map_err(|error| self.blocker(error))?;
            let (component, _) = intent
                .handle
                .rsplit_once('@')
                .expect("native worktree handle");
            homeboy_core::worktree::refuse_claimed_branch(component, &source, &intent.head)
                .map_err(|error| self.blocker(error))?;
        }
        Ok(())
    }

    pub fn materialize(&self, plan: &mut AgentTaskPlan, owner: &str) -> Result<()> {
        let Some((intent, source)) = self.resolve(plan)? else {
            return self.check_worktree_head(plan);
        };
        let root = self
            .ensure(&intent, &source, owner)
            .map_err(|error| self.blocker(error))?;
        super::cook_workspace::bind_materialized_cook_component_workspace(plan, &root, None)
            .map_err(|error| self.blocker(error))?;
        let identity = crate::agent_task_workspace_identity::attest_workspace(&root)
            .map_err(|error| self.blocker(error))?;
        let root = root.display().to_string();
        plan.metadata["cook_provision"]["action"] = "existing".into();
        plan.metadata["cook_provision"]["published_workspace"] =
            serde_json::json!({"root": root, "handle": intent.handle});
        for task in &mut plan.tasks {
            task.workspace.mode = crate::agent_task::AgentTaskWorkspaceMode::Existing;
            task.workspace.root = Some(root.clone());
            task.executor.remap_workspace_root(&root);
            task.workspace.task_url = intent.task_url.clone();
            task.workspace.materialization = serde_json::Value::Null;
            // The published commit is authoritative, not a previous attempt's
            // scratch baseline or a patch replay from that baseline.
            if let Some(metadata) = task.metadata.as_object_mut() {
                WorkspaceEvidence::Continuation.remove(metadata);
            }
            task.clear_initial_candidate_baseline();
            if let Some(cook_loop) = task
                .inputs
                .get_mut("cook_loop")
                .and_then(serde_json::Value::as_object_mut)
            {
                cook_loop.remove("artifact_provenance");
            }
            WorkspaceEvidence::Identity.set(&mut task.metadata, identity.clone());
        }
        Ok(())
    }

    fn check_worktree_head(&self, plan: &AgentTaskPlan) -> Result<()> {
        let Some(published) = super::cook_recovery::published_head_sha(self.publication) else {
            return Ok(());
        };
        let bound_root = review_workspace_root(self.publication, plan)?;
        let Some(root) = bound_root.as_deref().or_else(|| {
            plan.tasks
                .first()
                .and_then(|task| task.workspace.root.as_deref())
        }) else {
            return Ok(());
        };
        if git::run_git_output_with_env_timeout(
            Path::new(root),
            &["merge-base", "--is-ancestor", "--", &published, "HEAD"],
            "check published Cook worktree ancestry",
            &[],
            Duration::from_secs(5),
        )
        .is_ok_and(|output| output.status.success())
        {
            return Ok(());
        }
        let warning = super::recorded_finalization_receipt(self.publication.cook_delivery())
            .and_then(|receipt| super::publication_receipt(receipt).worktree_warning);
        let repair = match warning {
            Some(warning) => format!("{warning}. Clear the reported obstruction, then"),
            None => "Clear any local obstruction, then".into(),
        };
        Err(Error::validation_invalid_argument(
            "published_worktree_not_advanced",
            format!("Cannot start review feedback: the worktree at {root} does not contain the published commit {published}. {repair} fast-forward the worktree to the published commit."),
            Some(self.recipe.cook_id.clone()),
            None,
        ))
    }

    /// Rebuild only when the published Cook's recorded controller worktree is
    /// gone. Transient baselines and Lab runner paths are not that worktree.
    fn missing(&self, plan: &AgentTaskPlan) -> bool {
        let initial = &self.recipe.attempts[0].plan;
        let destination = self
            .publication
            .cook_delivery()
            .delivery()
            .and_then(|delivery| delivery.destination);
        let recorded = self.recipe.finalization["source_worktree_path"]
            .as_str()
            .or_else(|| {
                self.recipe.finalization["to_worktree"]
                    .as_str()
                    .filter(|path| Path::new(path).is_absolute())
            });
        let missing = recorded
            .into_iter()
            .chain(initial.metadata["cook_provision"]["path"].as_str())
            .chain(
                destination
                    .as_ref()
                    .and_then(|target| target.path.as_deref()),
            )
            .any(|path| !Path::new(path).is_dir());
        missing && rebuilt_workspace_root(plan).is_none()
    }

    fn resolve(&self, plan: &AgentTaskPlan) -> Result<Option<(WorktreeProvisionIntent, PathBuf)>> {
        if !self.missing(plan) {
            return Ok(None);
        }
        self.intent(&self.recipe.attempts[0].plan)
            .map(Some)
            .map_err(|error| self.blocker(error))
    }

    fn intent(&self, initial: &AgentTaskPlan) -> Result<(WorktreeProvisionIntent, PathBuf)> {
        let identity = &initial.metadata["cook_repository_identity"];
        let provision = &initial.metadata["cook_provision"]["provision_intent"];
        let source = [
            identity["repository_path"]
                .as_str()
                .filter(|path| Path::new(path).is_dir()),
            identity["component_id"].as_str(),
            provision["repo"].as_str(),
            identity["repository_name"].as_str(),
            initial.metadata["repo"].as_str(),
            self.recipe.finalization["to_worktree"]
                .as_str()
                .filter(|path| !Path::new(path).is_absolute())
                .and_then(|handle| handle.split_once('@').map(|(repo, _)| repo)),
        ]
        .into_iter()
        .flatten()
        .find_map(|repo| homeboy_core::worktree::create_source_checkout(repo).ok())
        .ok_or_else(|| {
            Error::invalid_argument(
                "repo",
                "no repository checkout is available for native Cook provisioning",
            )
        })?;
        let pr = super::cook_recovery::published_feedback_pr_url(self.pr)?;
        let (repository, _) = pr.rsplit_once("/pull/").expect("validated PR URL");
        let remote = git::resolve_default_remote(&source);
        let expected = super::cook_workspace::cook_remote_identity(repository);
        if expected.is_none()
            || git::output_optional(
                &source,
                &["config", "--get", &format!("remote.{remote}.url")],
            )
            .as_deref()
            .and_then(super::cook_workspace::cook_remote_identity)
                != expected
        {
            return Err(Error::invalid_argument(
                "repo",
                "the available checkout does not match the published PR repository",
            ));
        }
        let destination = self
            .publication
            .cook_delivery()
            .delivery()
            .and_then(|delivery| delivery.destination);
        let head = self.recipe.finalization["head"]
            .as_str()
            .or_else(|| {
                destination
                    .as_ref()
                    .and_then(|target| target.branch.as_deref())
            })
            .or_else(|| provision["head"].as_str())
            .filter(|head| !head.is_empty())
            .ok_or_else(|| {
                Error::invalid_argument("head", "the Cook has no recorded publication branch")
            })?;
        let repo = source.display().to_string();
        let intent = WorktreeProvisionIntent {
            handle: worktree_provider::native_handle_for_branch(&repo, head)?,
            repo,
            base: self.recipe.finalization["base"]
                .as_str()
                .unwrap_or("HEAD")
                .into(),
            head: head.into(),
            task_url: Some(pr.into()),
        };
        Ok((intent, source))
    }

    fn candidate_sha(&self) -> Option<String> {
        super::cook_recovery::published_head_sha(self.publication)
            .or_else(|| super::cook_feedback::delivery_candidate(self.publication))
            .filter(|sha| {
                matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
    }

    fn pr_ref(intent: &WorktreeProvisionIntent) -> String {
        let number = intent
            .task_url
            .as_deref()
            .and_then(|pr| pr.rsplit('/').next())
            .expect("validated PR URL");
        format!("refs/pull/{number}/head")
    }

    fn check_head(&self, intent: &WorktreeProvisionIntent, source: &Path) -> Result<()> {
        let remote = git::resolve_default_remote(source);
        git::run_git_with_env_timeout(
            source,
            &["ls-remote", "--exit-code", &remote, &Self::pr_ref(intent)],
            "inspect published Cook PR head",
            &git_env(),
            Duration::from_secs(5),
        )
        .map(|_| ())
        .or_else(|error| {
            let Some(sha) = self.candidate_sha() else {
                return Err(error);
            };
            if super::cook_attempt_workspace::resolve_candidate_tree(source, &sha).is_some() {
                return Ok(());
            }
            // A server need not advertise a raw SHA. Probe it without writing
            // into the primary checkout or provisioning the destination.
            let url = git::remote_url(source, &remote).ok_or(error)?;
            let probe = super::cook_workspace::isolated_cook_base_repository(source, &url)?;
            git::run_git_with_env_timeout(
                probe.path(),
                &["fetch", "--no-tags", "origin", &sha],
                "inspect recorded Cook candidate",
                &git_env(),
                Duration::from_secs(5),
            )
            .map(|_| ())
        })
    }

    fn ensure(
        &self,
        intent: &WorktreeProvisionIntent,
        source: &Path,
        owner: &str,
    ) -> Result<PathBuf> {
        let remote = git::resolve_default_remote(source);
        let context = "fetch published Cook candidate";
        let deadline = Instant::now() + Duration::from_secs(30);
        let head = git::with_remote_tracking_authority_until(source, context, deadline, |_| {
            let fetch = |reference: &str| {
                git::run_git_with_env_timeout(
                    source,
                    &["fetch", "--no-tags", &remote, reference],
                    context,
                    &git_env(),
                    deadline.saturating_duration_since(Instant::now()),
                )?;
                git::run_git_trimmed(source, &["rev-parse", "FETCH_HEAD^{commit}"])
            };
            fetch(&Self::pr_ref(intent)).or_else(|error| match self.candidate_sha() {
                Some(sha) => git::run_git_trimmed(
                    source,
                    &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
                )
                .or_else(|_| fetch(&sha)),
                None => Err(error),
            })
        })?;
        let mut intent = intent.clone();
        // A new branch must start at the published commit, even if the target
        // branch has advanced since publication and there is no tracking ref.
        intent.base.clone_from(&head);
        let provision = worktree_provider::ensure_worktree_provision(
            &intent,
            &WorktreeProvisionLifecycle {
                purpose: "agent_task_cook".into(),
                owner_run_ref: owner.into(),
                cleanup_policy: worktree_provider::WorktreeCleanupPolicy::RemoveOnSuccess,
            },
        )?;
        let root = PathBuf::from(provision.destination.ownership.path);
        // Do not overwrite local work. The native provider can adopt a branch
        // that still exists locally; advance it only when the PR contains it.
        let root = worktree_provider::require_linked_worktree_mutation_path(&root, &intent.handle)?;
        crate::agent_task_promotion::destination::check_cook_owner(&root, &self.recipe.cook_id)?;
        homeboy_core::worktree::enforce_write_ownership(&root, Some(owner), false)?;
        let current = git::run_git_trimmed(&root, &["rev-parse", "HEAD"])?;
        super::cook_attempt_workspace::assert_attempt_workspace_at_base(&root, &current)?;
        if current != head {
            git::run_git_trimmed(&root, &["merge", "--ff-only", &head])?;
        }
        super::cook_attempt_workspace::assert_attempt_workspace_at_base(&root, &head)?;
        crate::agent_task_promotion::destination::record(&root, &self.recipe.cook_id)?;
        Ok(root)
    }

    fn blocker(&self, cause: Error) -> Error {
        let mut error = Error::invalid_argument(
            BLOCKER,
            format!(
                "{BLOCKER}: cannot rebuild the missing Cook workspace for {}: {}",
                self.pr,
                homeboy_core::redaction::redact_string(&cause.message)
            ),
        );
        error.details["failure"] = BLOCKER.into();
        error
    }
}

fn git_env() -> [(String, String); 1] {
    [("GIT_TERMINAL_PROMPT".into(), "0".into())]
}
