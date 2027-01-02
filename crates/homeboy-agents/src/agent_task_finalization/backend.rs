use super::AgentTaskPrDurableRun;
use super::{
    AgentTaskPrDurableGateProof, AgentTaskPrFinalizationBackend, AgentTaskPrRef,
    AgentTaskPrResolvedBase, AgentTaskPublicationBinding, AgentTaskPublicationGitTracking,
    PublicationConnection, PublicationPrText,
};
use homeboy_core::error::{Error, Result};
use homeboy_core::git::run_git_trimmed;
use homeboy_core::git::{
    classify_git_push_failure, pr_create_with_token, pr_edit_with_token, pr_find_with_token,
    pr_ready_with_token, pr_view_with_token, push_in_checkout,
    remote_branch_head_over_push_transport, resolve_effective_push_url, run_git, GitPushRemote,
    GitPushTransportClass, GitPushTransportKind, PrCreateOptions, PrEditOptions, PrFindOptions,
    PrState, PushOptions, DEFAULT_NON_INTERACTIVE_PUSH_TIMEOUT,
};
use std::path::Path;
use std::time::{Duration, Instant};

use homeboy_core::git::release_download::{parse_github_url, GitHubRepo};

fn origin_repository(path: &str) -> Option<GitHubRepo> {
    // A Git URL rewrite can change the transport without changing the PR repository.
    run_git_trimmed(Path::new(path), &["config", "--get", "remote.origin.url"])
        .ok()
        .and_then(|url| parse_github_url(&url))
}

/// The remote-tracking ref of the publication branch `head` on its push
/// remote: commits already pushed there are the candidate's own (#20406).
pub(crate) fn own_remote_ref(path: &str, head: Option<&str>) -> Result<Option<String>> {
    match head {
        Some(head) => Ok(publication_connection(path, false)?.own_remote_ref(Some(head))),
        None => Ok(None),
    }
}

fn resolve_publication_route(
    path: &str,
    base: Option<&GitHubRepo>,
    hosts: &std::collections::HashMap<String, homeboy_core::defaults::GitHostConfig>,
) -> Result<super::AgentTaskPublicationRoute> {
    let mut route = super::AgentTaskPublicationRoute {
        route: "direct".into(),
        push_remote: "origin".into(),
        head_repository: base
            .map(|repo| format!("{}/{}", repo.owner, repo.repo))
            .unwrap_or_default(),
    };
    let Some(base) = base else { return Ok(route) };
    let policy = hosts
        .iter()
        .find(|(host, _)| host.eq_ignore_ascii_case(&base.host))
        .map(|(_, policy)| policy);
    let Some(policy) = policy else {
        return Ok(route);
    };
    let Some(owners) = &policy.direct_owners else {
        return Ok(route);
    };
    if owners
        .iter()
        .any(|owner| owner.eq_ignore_ascii_case(&base.owner))
    {
        return Ok(route);
    }
    let fork_owner = policy.fork_owner.as_deref().filter(|owner| !owner.trim().is_empty()).ok_or_else(|| {
        Error::git_command_failed(format!(
            "origin is {}/{} on {}; direct_owners={owners:?} selects fork publication but fork_owner is missing; set git_hosts.{}.fork_owner to your fork owner before retrying finalization.", base.owner, base.repo, base.host, base.host
        ))
    })?;
    let mut matches = Vec::new();
    for remote in run_git_trimmed(Path::new(path), &["remote"])?.lines() {
        let url = run_git_trimmed(
            Path::new(path),
            &["config", "--get", &format!("remote.{remote}.pushurl")],
        )
        .or_else(|_| {
            run_git_trimmed(
                Path::new(path),
                &["config", "--get", &format!("remote.{remote}.url")],
            )
        })?;
        if let Some(repo) = parse_github_url(&url) {
            if repo.host.eq_ignore_ascii_case(&base.host)
                && repo.owner.eq_ignore_ascii_case(fork_owner)
                && repo.repo.eq_ignore_ascii_case(&base.repo)
            {
                matches.push(remote.to_string());
            }
        }
    }
    if matches.len() != 1 {
        let remediation = if matches.is_empty() {
            format!("run `gh repo fork {}/{} --clone=false` then `git remote add {fork_owner} https://{}/{fork_owner}/{}.git`", base.owner, base.repo, base.host, base.repo)
        } else {
            format!("remove duplicate fork remotes with `git remote remove <duplicate>` until exactly one remote points to {fork_owner}/{}", base.repo)
        };
        return Err(Error::git_command_failed(format!(
            "origin is {}/{} on {}; direct_owners={owners:?}, fork_owner={fork_owner}; expected one fork remote for {fork_owner}/{}, observed {} ({matches:?}); {remediation}, then retry finalization.", base.owner, base.repo, base.host, base.repo, matches.len()
        )));
    }
    // A base-owner App cannot push to a personal fork. Fork publication uses
    // the user's gh/Git credentials, never the base installation token.
    route.route = "fork".into();
    route.push_remote = matches.remove(0);
    route.head_repository = format!("{fork_owner}/{}", base.repo);
    Ok(route)
}

/// An installation token and its issuer, scoped to the already resolved route.
pub(super) struct PublicationAppAuth {
    mint: Box<dyn Fn() -> Result<String> + Send + Sync>,
    token: String,
    issued_at: Instant,
}

impl PublicationAppAuth {
    fn new(mint: impl Fn() -> Result<String> + Send + Sync + 'static) -> Result<Self> {
        let issued_at = Instant::now();
        let token = mint()?;
        Ok(Self {
            mint: Box::new(mint),
            token,
            issued_at,
        })
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }

    fn refresh_before_push(&mut self) -> Result<()> {
        // Installation tokens last one hour. Leave time for the push, its
        // observation, and the PR operations that reuse this credential.
        const REFRESH_AFTER: Duration = Duration::from_secs(45 * 60);
        if self.issued_at.elapsed() >= REFRESH_AFTER {
            let issued_at = Instant::now();
            self.token = (self.mint)()?;
            self.issued_at = issued_at;
        }
        Ok(())
    }
}

fn publication_connection(path: &str, authenticate: bool) -> Result<PublicationConnection> {
    let config = homeboy_core::defaults::load_config_for_read().map_err(|error| {
        publication_observation_context(error, "publication route: read config")
    })?;
    let base_repo = origin_repository(path);
    let route = resolve_publication_route(path, base_repo.as_ref(), &config.git_hosts)?;
    let app_auth = if authenticate && route.route != "fork" {
        config
            .github_app
            .map(|app| {
                let repo = base_repo.clone().ok_or_else(|| {
                    Error::git_command_failed("Cannot resolve publication repository")
                })?;
                PublicationAppAuth::new(move || {
                    homeboy_core::git::github_app::mint(Some(&app), &repo)
                        .map(|credential| {
                            credential
                                .expect("configured GitHub App")
                                .token()
                                .to_owned()
                        })
                        .map_err(|error| {
                            publication_observation_context(
                                error,
                                "publication credential: mint GitHub App token",
                            )
                        })
                })
            })
            .transpose()?
    } else {
        None
    };
    Ok(PublicationConnection {
        route: base_repo.as_ref().map(|_| route),
        base_repo,
        app_auth,
    })
}

pub struct RealAgentTaskPrFinalizationBackend;

impl AgentTaskPrFinalizationBackend for RealAgentTaskPrFinalizationBackend {
    fn added_candidate_paths(&mut self, path: &str, base: &str, tree: &str) -> Result<Vec<String>> {
        let output = run_git(
            Path::new(path),
            &[
                "diff",
                "--no-renames",
                "--diff-filter=A",
                "--name-only",
                "-z",
                base,
                tree,
                "--",
            ],
            "inspect added candidate paths for publication",
        )?;
        Ok(output
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect())
    }
    fn publication_connection(
        &mut self,
        path: &str,
        authenticate: bool,
    ) -> Result<PublicationConnection> {
        publication_connection(path, authenticate)
    }

    fn read_publication_target_and_pr(
        &mut self,
        connection: &PublicationConnection,
        options: &super::AgentTaskPrFinalizationOptions,
        head: &str,
        verified_base: &str,
        candidate: &crate::agent_task::AgentTaskCandidate,
    ) -> super::target::PublicationReads {
        use homeboy_engine_primitives::phase_timing::PhaseTimer;
        std::thread::scope(|scope| {
            let mut lookup =
                PhaseTimer::current().into_wall_guard("publish.finalization.prepare.lookup_pr");
            let lookup = scope.spawn(move || {
                let result = Self.find_open_pr(
                    connection,
                    options.component_id.as_deref(),
                    &options.path,
                    &options.base,
                    head,
                );
                lookup.complete(result.is_err());
                result
            });
            let mut lookup = Some(lookup);
            let mut pr = None;
            let mut join_lookup = || {
                if let Some(lookup) = lookup.take() {
                    pr = Some(
                        lookup
                            .join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                    );
                }
                pr.as_ref()
                    .is_some_and(|result| result.as_ref().is_ok_and(Option::is_some))
            };
            let target = PhaseTimer::current().time("publish.finalization.prepare.target", || {
                super::target::observe_publication_target(
                    self,
                    connection,
                    options,
                    head,
                    verified_base,
                    candidate,
                    &mut join_lookup,
                )
            });
            join_lookup();
            (pr.expect("PR lookup was joined"), target)
        })
    }
    fn publication_context(
        &mut self,
        run_id: &str,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    ) -> Result<(String, Option<String>)> {
        let config = homeboy_core::defaults::load_config_for_read()?;
        let identity = homeboy_core::git::github_app::identity(config.github_app.as_ref());
        let record = match lifecycle_store.read_record(run_id) {
            Ok(record) => record,
            Err(error) if error.message.contains("agent-task run record not found") => {
                return Ok((identity, None))
            }
            Err(error) => return Err(error),
        };
        let requester = record
            .controller_record()
            .client
            .as_ref()
            .and_then(|client| client.requester.clone());
        lifecycle_store.record_publication_identity(run_id, &identity)?;
        Ok((identity, requester))
    }

    fn hydrate_run_in_store(
        &mut self,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<AgentTaskPrDurableRun> {
        Ok(AgentTaskPrDurableRun::from_record(
            &lifecycle_store.read_record(run_id)?,
        ))
    }

    fn hydrate_gate_proof_in_store(
        &mut self,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<AgentTaskPrDurableGateProof> {
        let run_id = lifecycle_store.read_record(run_id)?.run_id;
        let promotion = crate::agent_task_service::persisted_promotion_for_attempt_in_store(
            lifecycle_store,
            &run_id,
        )?
        .ok_or_else(missing_promotion)?;
        Ok(AgentTaskPrDurableGateProof { run_id, promotion })
    }

    fn hydrate_optional_gate_proof_in_store(
        &mut self,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<Option<AgentTaskPrDurableGateProof>> {
        optional_gate_proof(lifecycle_store.read_record(run_id)?)
    }

    fn current_branch(&mut self, path: &str) -> Result<String> {
        let output = homeboy_core::git::run_git_output(
            Path::new(path),
            &["rev-parse", "--abbrev-ref", "HEAD"],
            "observe publication checkout",
        )
        .map_err(|error| Error::git_command_failed(error.to_string()))?;
        if !output.status.success() {
            return Err(Error::git_command_failed(format!(
                "git rev-parse failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn resolve_base(&mut self, path: &str, base: &str) -> Result<AgentTaskPrResolvedBase> {
        let reference = format!("refs/homeboy/finalization/base/{base}");
        let output = homeboy_core::git::with_remote_tracking_authority_until(
            Path::new(path),
            "fetch requested finalization base",
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            |remaining| {
                homeboy_core::git::run_git_output_with_env_timeout(
                    Path::new(path),
                    &[
                        "fetch",
                        "--no-tags",
                        "origin",
                        &format!("refs/heads/{base}:{reference}"),
                    ],
                    "fetch requested finalization base",
                    &[],
                    remaining,
                )
            },
        )?;
        if !output.status.success() {
            return Err(Error::validation_invalid_argument(
                "base",
                format!(
                    "could not fetch requested base `refs/heads/{base}` from origin; verify remote access and that the branch exists, then retry: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                None,
                None,
            ));
        }
        let sha = run_git_trimmed(
            Path::new(path),
            &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
        )?;
        Ok(AgentTaskPrResolvedBase { reference, sha })
    }

    fn resolve_verified_base(
        &mut self,
        path: &str,
        verified_base_sha: &str,
    ) -> Result<AgentTaskPrResolvedBase> {
        if !is_git_object_id(verified_base_sha) {
            return Err(Error::validation_invalid_argument(
                "verified_base_sha",
                "verified base snapshot must be a full Git object ID",
                Some(verified_base_sha.to_string()),
                None,
            ));
        }
        let sha = run_git_trimmed(Path::new(path), &[
                "rev-parse",
                "--verify",
                &format!("{verified_base_sha}^{{commit}}"),
            ])
        .or_else(|_| {
            let fetch = homeboy_core::git::with_remote_tracking_authority_until(
                Path::new(path),
                "materialize verified finalization base",
                std::time::Instant::now() + std::time::Duration::from_secs(30),
                |remaining| homeboy_core::git::run_git_output_with_env_timeout(
                    Path::new(path),
                    &[
                        "fetch",
                        "--no-tags",
                        "--no-write-fetch-head",
                        "origin",
                        verified_base_sha,
                    ],
                    "materialize verified finalization base",
                    &[],
                    remaining,
                ),
            )?;
            if !fetch.status.success() {
                return Err(Error::validation_invalid_argument(
                    "verified_base_sha",
                    format!(
                        "verified base snapshot is unavailable locally and origin could not materialize exact commit `{verified_base_sha}`; retry from a worktree with origin access: {}",
                        String::from_utf8_lossy(&fetch.stderr).trim()
                    ),
                    Some(verified_base_sha.to_string()),
                    None,
                ));
            }
            run_git_trimmed(Path::new(path), &[
                    "rev-parse",
                    "--verify",
                    &format!("{verified_base_sha}^{{commit}}"),
                ])
            .map_err(|_| {
                Error::validation_invalid_argument(
                    "verified_base_sha",
                    "origin did not materialize the persisted verified base snapshot as a commit",
                    Some(verified_base_sha.to_string()),
                    None,
                )
            })
        })?;
        if sha != verified_base_sha {
            return Err(Error::validation_invalid_argument(
                "verified_base_sha",
                "verified base snapshot did not resolve to the supplied immutable Git object ID",
                Some(verified_base_sha.to_string()),
                None,
            ));
        }
        Ok(AgentTaskPrResolvedBase {
            reference: verified_base_sha.to_string(),
            sha,
        })
    }

    fn publication_base_sha(&mut self, path: &str, base: &str) -> Result<Option<String>> {
        let output = homeboy_core::git::run_git_output(
            Path::new(path),
            &[
                "ls-remote",
                "--heads",
                "origin",
                &format!("refs/heads/{base}"),
            ],
            "observe publication checkout",
        )?;
        if !output.status.success() {
            return Err(Error::git_command_failed(format!(
                "could not observe live origin base `{base}` before publication: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let sha = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .filter(|sha| is_git_object_id(sha))
            .map(str::to_string)
            .ok_or_else(|| {
                Error::git_command_failed(format!(
                    "origin has no observable target branch `{base}`"
                ))
            })?;
        Ok(Some(sha))
    }

    fn publication_head_sha(
        &mut self,
        connection: &PublicationConnection,
        path: &str,
        head: &str,
    ) -> Result<Option<String>> {
        remote_branch_head(connection, path, head)
    }

    fn publication_divergence(
        &mut self,
        path: &str,
        branch: &str,
        verified_base_sha: &str,
        live_sha: &str,
    ) -> Option<(u64, u64)> {
        if !is_git_object_id(verified_base_sha) || !is_git_object_id(live_sha) {
            return None;
        }
        let present = |sha: &str| {
            run_git_trimmed(
                Path::new(path),
                &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
            )
            .is_ok()
        };
        if !present(live_sha) {
            // The live tip was observed with ls-remote; materialize it into a
            // Homeboy-owned ref so its distance from the gated base is countable.
            let reference = format!("refs/homeboy/finalization/live/{branch}");
            let fetched = homeboy_core::git::with_remote_tracking_authority_until(
                Path::new(path),
                "fetch live finalization base",
                std::time::Instant::now() + std::time::Duration::from_secs(30),
                |remaining| {
                    homeboy_core::git::run_git_output_with_env_timeout(
                        Path::new(path),
                        &[
                            "fetch",
                            "--no-tags",
                            "--no-write-fetch-head",
                            "origin",
                            &format!("+refs/heads/{branch}:{reference}"),
                        ],
                        "fetch live finalization base",
                        &[],
                        remaining,
                    )
                },
            )
            .ok()?;
            if !fetched.status.success() || !present(live_sha) {
                return None;
            }
        }
        let counts = run_git_trimmed(
            Path::new(path),
            &[
                "rev-list",
                "--left-right",
                "--count",
                &format!("{verified_base_sha}...{live_sha}"),
            ],
        )
        .ok()?;
        let mut counts = counts.split_whitespace().map(str::parse);
        match (counts.next(), counts.next()) {
            (Some(Ok(ahead)), Some(Ok(behind))) => Some((ahead, behind)),
            _ => None,
        }
    }

    fn reconcile_with_target(
        &mut self,
        connection: &PublicationConnection,
        options: &super::AgentTaskPrFinalizationOptions,
        target: &super::PublicationTarget,
        candidate: &crate::agent_task::AgentTaskCandidate,
        gated_base: &str,
        original_commit: &str,
        promotion: Option<&crate::agent_task_promotion::AgentTaskPromotionReport>,
        lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    ) -> Result<super::TargetMove> {
        super::reverification::reconcile_with_target(
            connection,
            options,
            target,
            candidate,
            gated_base,
            original_commit,
            promotion,
            |promotion, replayed| {
                super::reverification::run_publication_gates(
                    options,
                    promotion,
                    replayed,
                    lifecycle_store,
                )
            },
        )
    }

    fn publication_contains(
        &mut self,
        path: &str,
        gated_base: &str,
        live_sha: &str,
        candidate: &crate::agent_task::AgentTaskCandidate,
    ) -> Result<bool> {
        self.resolve_verified_base(path, live_sha)?;
        let root = Path::new(path);
        homeboy_core::git::replay_onto(root, Some(gated_base), live_sha, &candidate.candidate_sha)?
            .is_contained_in(root, live_sha)
    }

    fn validate_publication_identity(
        &mut self,
        path: &str,
    ) -> Result<homeboy_core::git::GitIdentityProof> {
        homeboy_core::git::validate_publication_identity(path)
    }

    fn prepare_manual_candidate(
        &mut self,
        path: &str,
        base: &str,
    ) -> Result<(crate::agent_task::AgentTaskCandidate, Vec<String>)> {
        let head = run_git_trimmed(Path::new(path), &["rev-parse", "HEAD"])?;
        let root = Path::new(path);
        let tree = crate::agent_task_candidate_tree::workspace_tree(root)?;
        let tree_sha = crate::agent_task_generated_paths::candidate_without_generated_changes(
            root, base, &tree,
        )?;
        // A staged merge is a merge commit, not a flat tree on HEAD: its
        // parents are what keep the published branch from re-carrying what
        // it merged (#17346).
        let merged = homeboy_core::git::pending_merge(Path::new(path))?;
        let candidate_sha = if merged.is_empty() {
            head
        } else {
            // The checkout's own configured identity, as for a harvested candidate.
            let identity = crate::agent_task::AgentTaskCandidateCommit::resolve(
                Path::new(path),
                None,
                None,
                None,
            );
            let name = format!("user.name={}", identity.author_name);
            let email = format!("user.email={}", identity.author_email);
            let mut args = vec![
                "-c",
                name.as_str(),
                "-c",
                email.as_str(),
                "commit-tree",
                tree_sha.as_str(),
                "-p",
                head.as_str(),
            ];
            for parent in &merged {
                args.extend(["-p", parent.as_str()]);
            }
            args.extend(["-m", "Staged Cook candidate"]);
            run_git_trimmed(Path::new(path), &args)?
        };
        let files = run_git_trimmed(Path::new(path), &["diff", "--name-only", base, &tree_sha])?
            .lines()
            .map(str::to_string)
            .collect();
        Ok((
            crate::agent_task::AgentTaskCandidate {
                excluded_dependency_paths: 0,
                base_sha: base.into(),
                candidate_sha,
                tree_sha,
            },
            files,
        ))
    }

    fn candidate_dates(&mut self, path: &str, candidate_sha: &str) -> Result<(String, String)> {
        let dates = run_git_trimmed(
            Path::new(path),
            &["show", "-s", "--format=%aI%n%cI", candidate_sha],
        )?;
        let mut lines = dates.lines();
        Ok((
            lines.next().unwrap_or_default().into(),
            lines.next().unwrap_or_default().into(),
        ))
    }

    fn publish_tree(
        &mut self,
        connection: &PublicationConnection,
        path: &str,
        candidate: &crate::agent_task::AgentTaskCandidate,
        parent: &str,
        head: Option<&str>,
        message: &str,
        dates: &(String, String),
    ) -> Result<String> {
        let root = Path::new(path);
        if crate::agent_task_generated_paths::candidate_without_generated_changes(
            root,
            parent,
            &candidate.tree_sha,
        )? != candidate.tree_sha
        {
            return Err(Error::invalid_argument(
                "candidate",
                "Cook cannot publish changes to generated paths; rebuild the candidate without them and rerun its gates",
            ));
        }
        let merged = homeboy_core::git::merged_parents(root, parent, &candidate.candidate_sha)?;
        let mut args = vec!["commit-tree", candidate.tree_sha.as_str(), "-p", parent];
        for merged in &merged {
            args.extend(["-p", merged.as_str()]);
        }
        args.extend(["-m", message]);
        let output = homeboy_core::git::run_git_output_with_env(
            Path::new(path),
            &args,
            "observe publication checkout",
            &[
                ("GIT_AUTHOR_DATE".into(), dates.0.clone()),
                ("GIT_COMMITTER_DATE".into(), dates.1.clone()),
            ],
        )
        .map_err(|error| Error::git_command_failed(error.to_string()))?;
        if !output.status.success() {
            return Err(Error::git_command_failed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        let published = String::from_utf8_lossy(&output.stdout).trim().to_string();
        super::publication_write::ensure_delta_equivalent(
            root,
            candidate,
            &published,
            connection.own_remote_ref(head).as_deref(),
        )?;
        Ok(published)
    }

    fn push_branch(
        &mut self,
        connection: &mut PublicationConnection,
        path: &str,
        commit_sha: &str,
        head: &str,
        expected: Option<&str>,
    ) -> Result<AgentTaskPublicationGitTracking> {
        // Re-verification on a moved target may have outlived the original token.
        if let Some(auth) = &mut connection.app_auth {
            auth.refresh_before_push()?;
        }
        // Resolve the transport the push will actually use (pushurl beats a
        // pushInsteadOf rewrite) before mutating anything, so a classified
        // failure can report it (#10734).
        let push_remote = connection.push_remote();
        let effective_remote = resolve_effective_push_url(Path::new(path), push_remote).ok();
        // A push that already landed only leaves the local tracking to set up.
        if expected != Some(commit_sha) {
            let expected = expected.unwrap_or_default();
            let output = push_in_checkout(
                "",
                path,
                PushOptions {
                    remote_url: Some(
                        app_push_url(connection).unwrap_or_else(|| push_remote.to_string()),
                    ),
                    token: connection.token().map(str::to_string),
                    strip_extraheader: connection.token().is_some(),
                    refspec: Some(format!("{commit_sha}:refs/heads/{head}")),
                    lease: Some(format!("refs/heads/{head}:{expected}")),
                    non_interactive: true,
                    timeout: Some(DEFAULT_NON_INTERACTIVE_PUSH_TIMEOUT),
                    ..Default::default()
                },
            )?;
            if !output.success {
                let classification = classify_git_push_failure(&output.stderr);
                if classification != GitPushTransportClass::Other {
                    return Err(blocked_publication_push_error(
                        effective_remote.as_ref().unwrap_or(&GitPushRemote {
                            remote: push_remote.to_string(),
                            effective_push_url: String::new(),
                            transport_kind: GitPushTransportKind::Unknown,
                            host: None,
                        }),
                        classification,
                        &output.stderr,
                        PushPreflightPhase::Push,
                    ));
                }
                return Err(Error::git_command_failed(format!(
                    "git push failed: {}",
                    output.stderr
                )));
            }
        }
        let observed = remote_branch_head(connection, path, head)?;
        super::ensure_published_on_remote(head, commit_sha, observed.as_deref())?;
        let verified_remote_sha = observed.expect("verified remote SHA is present");

        let worktree_warning =
            super::publication_write::advance_publication_branch(Path::new(path), head, commit_sha);
        let upstream_ref = format!("refs/remotes/{push_remote}/{head}");
        run_git_trimmed(
            Path::new(path),
            &["update-ref", &upstream_ref, &verified_remote_sha],
        )?;
        // PR publication uses the explicit remote and head, not Git's local
        // upstream configuration. The shared config may be locked by another worktree.
        if let Err(error) =
            configure_publication_upstream(Path::new(path), push_remote, head, &upstream_ref)
        {
            eprintln!(
                "Cook publication warning: could not configure upstream for `{head}`: {error}"
            );
        }

        Ok(AgentTaskPublicationGitTracking {
            local_branch: head.to_string(),
            remote: push_remote.to_string(),
            upstream_ref,
            verified_remote_sha,
            worktree_warning,
        })
    }

    fn find_open_pr(
        &mut self,
        connection: &PublicationConnection,
        component_id: Option<&str>,
        path: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<AgentTaskPrRef>> {
        let output = pr_find_with_token(
            component_id,
            PrFindOptions {
                base: Some(base.to_string()),
                head: Some(connection.pr_head(head)),
                state: PrState::Open,
                limit: 10,
                path: Some(path.to_string()),
            },
            connection.token(),
        )?;
        Ok(output.items.into_iter().next().map(|item| AgentTaskPrRef {
            number: item.number,
            url: item.url,
            is_draft: item.is_draft,
        }))
    }

    fn open_pr_text(
        &mut self,
        connection: &PublicationConnection,
        component_id: Option<&str>,
        path: &str,
        number: u64,
    ) -> Result<PublicationPrText> {
        let view = pr_view_with_token(
            component_id,
            number,
            Some(path.to_string()),
            connection.token(),
        )?;
        Ok(PublicationPrText {
            title: view.title,
            body: view.body,
        })
    }

    fn create_pr(
        &mut self,
        connection: &PublicationConnection,
        component_id: Option<&str>,
        path: &str,
        base: &str,
        head: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<AgentTaskPrRef> {
        let output = pr_create_with_token(
            component_id,
            PrCreateOptions {
                base: base.to_string(),
                head: connection.pr_head(head),
                title: title.to_string(),
                body: body.to_string(),
                draft,
                path: Some(path.to_string()),
            },
            connection.token(),
        )?;
        Ok(AgentTaskPrRef {
            number: output.number.unwrap_or_default(),
            url: output.url.unwrap_or_default(),
            is_draft: draft,
        })
    }

    fn update_pr(
        &mut self,
        connection: &PublicationConnection,
        component_id: Option<&str>,
        path: &str,
        number: u64,
        title: &str,
        body: &str,
    ) -> Result<AgentTaskPrRef> {
        let output = pr_edit_with_token(
            component_id,
            PrEditOptions {
                number,
                title: Some(title.to_string()),
                body: Some(body.to_string()),
                path: Some(path.to_string()),
            },
            connection.token(),
        )?;
        Ok(AgentTaskPrRef {
            number,
            url: output.url.unwrap_or_default(),
            // Editing a PR's body and title never changes its review state.
            is_draft: false,
        })
    }

    fn mark_pr_ready(
        &mut self,
        connection: &PublicationConnection,
        component_id: Option<&str>,
        path: &str,
        number: u64,
    ) -> Result<()> {
        pr_ready_with_token(
            component_id,
            number,
            Some(path.to_string()),
            connection.token(),
        )?;
        Ok(())
    }

    fn verify_publication_binding(
        &mut self,
        connection: &PublicationConnection,
        path: &str,
        remote_sha: &str,
        candidate_sha: &str,
        changed_files: &[String],
        pr: &AgentTaskPrRef,
    ) -> Result<AgentTaskPublicationBinding> {
        let candidate_tree = run_git_trimmed(
            Path::new(path),
            &["rev-parse", &format!("{candidate_sha}^{{tree}}")],
        )?;
        let pr_value = gh_json(
            connection,
            path,
            &[
                "pr",
                "view",
                &pr.number.to_string(),
                "--json",
                "url,baseRefName,headRefName,headRefOid,headRepository,headRepositoryOwner",
            ],
        )?;
        let pr_head_sha = pr_value["headRefOid"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let base = connection.base_repo.as_ref().ok_or_else(|| {
            Error::git_command_failed("binding: publication route has no GitHub repository")
        })?;
        let url = pr_value["url"].as_str().unwrap_or_default();
        // GitHub can redirect an old origin to a renamed or transferred repo.
        let repository = publication_repository(url, &base.host, pr.number).ok_or_else(|| {
            Error::git_command_failed(format!(
                "binding: expected PR #{} URL on {}, observed {url:?}",
                pr.number, base.host
            ))
        })?;
        // Incomplete JSON is unavailable evidence, not an observed ref mismatch.
        if pr_head_sha.is_empty()
            || pr_value["baseRefName"].as_str().is_none()
            || pr_value["headRefName"].as_str().is_none()
        {
            return Err(Error::git_command_failed(
                "binding: gh returned incomplete repository or PR identity",
            ));
        }
        let head_repository = pr_head_repository_from_json(&pr_value);
        if head_repository.is_empty() {
            return Err(Error::git_command_failed(
                "binding: gh returned incomplete PR head repository",
            ));
        }
        Ok(AgentTaskPublicationBinding {
            candidate_sha: candidate_sha.to_string(),
            candidate_tree,
            remote_sha: remote_sha.to_string(),
            pr_head_sha,
            repository,
            head_repository,
            changed_files: super::normalize_changed_files(changed_files),
        })
    }
}

fn publication_repository(url: &str, expected_host: &str, number: u64) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if url.scheme() != "https" || !url.authority().eq_ignore_ascii_case(expected_host) {
        return None;
    }
    let mut parts = url.path_segments()?;
    let (owner, repo) = (parts.next()?, parts.next()?);
    if owner.is_empty()
        || repo.is_empty()
        || parts.next()? != "pull"
        || parts.next()?.parse::<u64>().ok()? != number
        || parts.next().is_some()
    {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn configure_publication_upstream(
    path: &Path,
    remote: &str,
    head: &str,
    upstream_ref: &str,
) -> Result<()> {
    let existing = run_git_trimmed(
        path,
        &[
            "rev-parse",
            "--symbolic-full-name",
            &format!("{head}@{{upstream}}"),
        ],
    );
    if existing.ok().as_deref() == Some(upstream_ref) {
        return Ok(());
    }

    // Git refuses an upstream outside the remote's fetch refspec, which
    // in a single-branch clone initially covers only its default branch.
    let wildcard = format!("refs/heads/*:refs/remotes/{remote}/*");
    let exact = format!("refs/heads/{head}:{upstream_ref}");
    let tracked = run_git_trimmed(
        path,
        &["config", "--get-all", &format!("remote.{remote}.fetch")],
    )
    .unwrap_or_default()
    .lines()
    .any(|refspec| {
        let refspec = refspec.trim().trim_start_matches('+');
        refspec == wildcard || refspec == exact
    });
    if !tracked {
        run_git_trimmed(path, &["remote", "set-branches", "--add", remote, head])?;
    }
    run_git_trimmed(
        path,
        &[
            "branch",
            "--set-upstream-to",
            &format!("{remote}/{head}"),
            head,
        ],
    )?;
    Ok(())
}

/// Finalization consumes the persisted promotion's content, so it reads it
/// through the resolving reader: large reports are stored as metadata
/// payload references, not inline (#16664).
fn optional_gate_proof(
    record: crate::agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<Option<AgentTaskPrDurableGateProof>> {
    let run_id = record.run_id.clone();
    Ok(
        crate::agent_task_service::persisted_promotion_from_record(&run_id, &record)?
            .map(|promotion| AgentTaskPrDurableGateProof { run_id, promotion }),
    )
}

fn missing_promotion() -> Error {
    Error::validation_invalid_argument(
        "run_id",
        "normal finalization requires the run's persisted applied promotion; run agent-task recover first or use --manual-finalization",
        None,
        None,
    )
}

/// Read the live remote branch head through the effective push transport
/// (#10734): the destination the publication push targets (pushurl beats a
/// `pushInsteadOf` rewrite), contacted the same way the push contacts it —
/// configured host transport, `GIT_TERMINAL_PROMPT=0`, SSH `BatchMode=yes`
/// only without a caller `GIT_SSH_COMMAND`, bounded by the push deadline —
/// so a read that cannot reach the push destination classifies as the same
/// recoverable blocked operator action as the push instead of an
/// unclassified failure.
fn remote_branch_head(
    connection: &PublicationConnection,
    path: &str,
    head: &str,
) -> Result<Option<String>> {
    let git_root = Path::new(path);
    if let (Some(token), Some(url)) = (connection.token(), app_push_url(connection)) {
        let url = url.replacen("https://", &format!("https://x-access-token:{token}@"), 1);
        let output = homeboy_core::git::run_git_output_with_env_timeout(
            git_root,
            &[
                "-c",
                "credential.helper=",
                "-c",
                "http.extraHeader=",
                "ls-remote",
                &url,
                &format!("refs/heads/{head}"),
            ],
            "read GitHub App publication head",
            &[("GIT_TERMINAL_PROMPT".into(), "0".into())],
            DEFAULT_NON_INTERACTIVE_PUSH_TIMEOUT,
        )
        .map_err(|_| Error::git_command_failed("GitHub App remote head read failed"))?;
        if !output.status.success() {
            return Err(Error::git_command_failed(
                "GitHub App remote head read failed",
            ));
        }
        return Ok(String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .map(str::to_owned));
    }
    let remote = connection.push_remote();
    let read = remote_branch_head_over_push_transport(git_root, remote, head)?;
    if !read.success {
        let classification = classify_git_push_failure(&read.stderr);
        if classification != GitPushTransportClass::Other {
            return Err(blocked_publication_push_error(
                &read.resolved,
                classification,
                &read.stderr,
                PushPreflightPhase::RemoteHeadRead,
            ));
        }
        return Err(Error::git_command_failed(format!(
            "could not read live `{remote}` head `{head}` before publication: {}",
            read.stderr
        )));
    }
    Ok(read.head)
}

/// Publication step a classified transport failure blocked, distinguishing
/// the pre-publication remote-head read from the push itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushPreflightPhase {
    Push,
    RemoteHeadRead,
}

impl PushPreflightPhase {
    fn label(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::RemoteHeadRead => "remote_head_read",
        }
    }

    fn blocked_action(self) -> &'static str {
        match self {
            Self::Push => "publication push to",
            Self::RemoteHeadRead => "pre-publication read of the remote head from",
        }
    }
}

/// A push (or the pre-publication remote-head read routed over the same push
/// transport) that failed for a classified transport/authentication reason is
/// a recoverable blocked operator action, not a candidate failure: the commit
/// already exists locally, and retrying finalization after recovery resumes
/// the same verified candidate without a duplicate commit or PR (#10734).
fn blocked_publication_push_error(
    resolved: &GitPushRemote,
    classification: GitPushTransportClass,
    stderr: &str,
    phase: PushPreflightPhase,
) -> Error {
    let policy = homeboy_core::redaction::RedactionPolicy::default();
    let sanitized_stderr = policy.redact_embedded_urls(stderr).trim().to_string();
    let host = resolved.host.clone().unwrap_or_default();
    let recovery = push_recovery_hint(resolved, classification, &host);
    let mut error = Error::internal_unexpected(format!(
        "{} remote `{}` over {} transport is blocked by a recoverable operator action ({}): retrying finalization after recovery reuses the same verified candidate; {}",
        phase.blocked_action(),
        resolved.remote,
        resolved.transport_kind.label(),
        classification.label(),
        sanitized_stderr,
    ))
    .with_retryable(true);
    error.details["field"] = serde_json::json!("publication_push");
    error.details["git_push_preflight"] = serde_json::json!({
        "schema": "homeboy/git-push-preflight/v1",
        "phase": phase.label(),
        "remote": resolved.remote,
        "effective_push_url": resolved.effective_push_url,
        "transport_kind": resolved.transport_kind.label(),
        "host": resolved.host,
        "classification": classification.label(),
        "git_stderr": sanitized_stderr,
        "recovery": recovery,
    });
    error.hints.push(homeboy_error::Hint { message: recovery });
    error
}

/// Generic, host-agnostic recovery wording. Homeboy never rewrites the
/// remote, disables commit signing, or injects credentials; it names the
/// operator-owned options instead.
fn push_recovery_hint(
    resolved: &GitPushRemote,
    classification: GitPushTransportClass,
    host: &str,
) -> String {
    let retry = "then retry finalization; the same verified candidate is reused without creating a duplicate commit or PR";
    match classification {
        GitPushTransportClass::SshAgentRefused
            if resolved.transport_kind == GitPushTransportKind::Ssh && !host.is_empty() =>
        {
            format!(
                "The SSH agent refused to sign for `{host}` (a user-presence-gated agent refuses while the screen is locked). Unlock the host or authorize the agent, {retry}. Alternatively, keep pushes working by configuring github_hosts.{host}.env with `url.https://{host}/.pushInsteadOf` to route pushes over HTTPS, and remove a redundant remote.{}.pushurl if one is set (Git ignores pushInsteadOf when an explicit pushurl exists).",
                resolved.remote
            )
        }
        GitPushTransportClass::SshAgentRefused => format!(
            "The SSH agent refused to sign. Unlock the host or authorize the agent, {retry}."
        ),
        GitPushTransportClass::SshAgentUnavailable => format!(
            "The SSH agent is unavailable (no agent connection could be opened). Restore the agent socket, {retry}."
        ),
        GitPushTransportClass::AuthRejected => format!(
            "The push was rejected by authentication. Restore credential access (authorize the SSH key or refresh the HTTPS credential helper), {retry}."
        ),
        GitPushTransportClass::TransportUnreachable => format!(
            "The push remote is currently unreachable (network, DNS, or proxy; some proxies only reconnect after the session is unlocked). Restore reachability, {retry}."
        ),
        GitPushTransportClass::Other => unreachable!("caller filters the Other class"),
    }
}

/// Run git and return trimmed stdout. Thin delegation to the canonical
/// `homeboy_core::git::run_git` so the command spelling and failure handling
/// live in one place (richer diagnostics: command, cwd, exit code, stderr).
/// `run_git` returns raw stdout, so trim here to preserve this wrapper's
/// long-standing trimmed contract for its call sites.
/// Tags an observation failure with the step that produced it, so a bare
/// `IO error` still names where publication evidence became unavailable.
fn publication_observation_context(mut error: Error, stage: &str) -> Error {
    if error.details.is_null() {
        error.details = serde_json::json!({});
    }
    if let Some(details) = error.details.as_object_mut() {
        details.insert("publication_observation".into(), serde_json::json!(stage));
    }
    error
}

fn app_push_url(connection: &PublicationConnection) -> Option<String> {
    connection.token()?;
    let repo = connection.base_repo.as_ref()?;
    Some(format!(
        "https://{}/{}/{}.git",
        repo.host, repo.owner, repo.repo
    ))
}

fn publication_gh_output(
    connection: &PublicationConnection,
    path: &str,
    args: &[&str],
) -> Result<std::process::Output> {
    let path = Path::new(path);
    let mut client = connection
        .base_repo
        .as_ref()
        .map(homeboy_core::git::GhClient::for_repo)
        .unwrap_or_else(homeboy_core::git::GhClient::ambient);
    if let Some(token) = connection.token() {
        client = client.with_token(token);
    }
    let mut output = client
        .output_in_checkout(args, path)
        .map_err(|_| Error::git_command_failed("Could not invoke gh"))?;
    if let Some(token) = connection.token() {
        output.stdout = String::from_utf8_lossy(&output.stdout)
            .replace(token, "[REDACTED]")
            .into_bytes();
        output.stderr = String::from_utf8_lossy(&output.stderr)
            .replace(token, "[REDACTED]")
            .into_bytes();
    }
    Ok(output)
}

fn gh_json(
    connection: &PublicationConnection,
    path: &str,
    args: &[&str],
) -> Result<serde_json::Value> {
    let output = publication_gh_output(connection, path, args).map_err(|error| {
        publication_observation_context(error, &format!("gh {}", args.join(" ")))
    })?;
    if !output.status.success() {
        return Err(Error::git_command_failed(format!(
            "gh {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| {
        Error::git_command_failed(format!(
            "gh {} returned invalid JSON: {error}",
            args.join(" ")
        ))
    })
}

/// Derives a PR head repository's `owner/name` slug from a `gh pr view --json
/// headRepository,headRepositoryOwner` payload.
///
/// `gh` does not populate `headRepository.nameWithOwner`; that field is only
/// present on `repo view`. The owner login must instead be read from the
/// separate `headRepositoryOwner` field and joined with `headRepository.name`.
/// If either half is missing, this returns an empty string so the publication
/// binding check fails closed instead of silently treating an unresolved
/// owner as a same-repository match.
fn pr_head_repository_from_json(pr_value: &serde_json::Value) -> String {
    let owner = pr_value["headRepositoryOwner"]["login"].as_str();
    let name = pr_value["headRepository"]["name"].as_str();
    match (owner, name) {
        (Some(owner), Some(name)) if !owner.is_empty() && !name.is_empty() => {
            format!("{owner}/{name}")
        }
        _ => String::new(),
    }
}

pub(super) fn is_git_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod pr_head_repository_tests {
    use super::pr_head_repository_from_json;
    use serde_json::json;

    #[test]
    fn head_repository_comes_from_the_gh_payload_and_fails_closed() {
        let owner = json!({"id": "O_kgDODalOjg", "login": "Extra-Chill"});
        let name = json!({"id": "R_kgDOP30Kgg", "name": "extrachill-events"});
        for (payload, expected) in [
            // Verified against `gh pr view 911 -R Extra-Chill/extrachill-events
            // --json headRepository,headRepositoryOwner,isCrossRepository`.
            (
                json!({"headRepository": name, "headRepositoryOwner": owner, "isCrossRepository": false}),
                "Extra-Chill/extrachill-events",
            ),
            // A fork head with the same repository name keeps the fork owner
            // rather than collapsing to the base repository's slug.
            (
                json!({
                    "headRepository": {"id": "R_fork", "name": "extrachill-events"},
                    "headRepositoryOwner": {"id": "O_fork", "login": "some-contributor"},
                    "isCrossRepository": true,
                }),
                "some-contributor/extrachill-events",
            ),
            (json!({"headRepository": name}), ""),
            (json!({"headRepositoryOwner": owner}), ""),
            (json!({}), ""),
        ] {
            assert_eq!(
                pr_head_repository_from_json(&payload),
                expected,
                "{payload}"
            );
        }
    }
}

#[cfg(test)]
pub(super) mod remote_base_tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    use homeboy_test_support::git::run as git;

    /// `GIT_SSH_COMMAND` is process-global, so tests that set it must not
    /// overlap. Rewrites go in repo-local config, never `GIT_CONFIG_*` env.
    static PUSH_TRANSPORT_ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    fn push_transport_env_lock() -> MutexGuard<'static, ()> {
        PUSH_TRANSPORT_ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("temp repo");
        git(repo.path(), &["init", "-b", "main"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("old.txt"), "old").expect("base file");
        std::fs::write(repo.path().join("removed.txt"), "removed").expect("base file");
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "base"]);
        repo
    }

    fn base(reference: &str, sha: &str) -> AgentTaskPrResolvedBase {
        AgentTaskPrResolvedBase {
            reference: reference.to_string(),
            sha: sha.to_string(),
        }
    }

    fn publication_repo() -> (tempfile::TempDir, tempfile::TempDir) {
        let origin = tempfile::tempdir().unwrap();
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        let repo = repo();
        git(
            repo.path(),
            &["remote", "add", "origin", origin.path().to_str().unwrap()],
        );
        git(repo.path(), &["push", "-u", "origin", "main"]);
        git(repo.path(), &["checkout", "-b", "feature"]);
        std::fs::write(repo.path().join("feature.txt"), "feature").unwrap();
        git(repo.path(), &["add", "feature.txt"]);
        git(repo.path(), &["commit", "-m", "feature"]);
        (repo, origin)
    }

    #[test]
    fn an_expired_publication_token_is_replaced_before_the_push() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        homeboy_core::test_support::with_isolated_home(|_| {
            for expired in [false, true] {
                let (repo, origin) = publication_repo();
                let path = repo.path().to_str().unwrap();
                let remote = "github.enterprise.test/example/fixture.git";
                git(
                    repo.path(),
                    &["remote", "set-url", "origin", &format!("https://{remote}")],
                );
                let expected = if expired { "token-2" } else { "token-1" };
                // Only the correct token can reach the real push destination.
                let rejected = origin.path().join("missing-repository");
                for token in ["token-1", "token-2"] {
                    let destination = if token == expected {
                        origin.path()
                    } else {
                        &rejected
                    };
                    git(
                        repo.path(),
                        &[
                            "config",
                            "--add",
                            &format!("url.{}.insteadOf", destination.display()),
                            &format!("https://x-access-token:{token}@{remote}"),
                        ],
                    );
                }
                let mut connection = publication_connection(path, false).unwrap();
                let mints = std::sync::Arc::new(AtomicUsize::new(0));
                let mut auth = PublicationAppAuth::new({
                    let mints = mints.clone();
                    move || {
                        Ok(format!(
                            "token-{}",
                            mints.fetch_add(1, Ordering::Relaxed) + 1
                        ))
                    }
                })
                .unwrap();
                if expired {
                    auth.issued_at -= Duration::from_secs(60 * 60);
                }
                connection.app_auth = Some(auth);
                let sha = homeboy_test_support::git::head(repo.path());
                let tracking = RealAgentTaskPrFinalizationBackend
                    .push_branch(&mut connection, path, &sha, "feature", None)
                    .unwrap();
                assert_eq!(tracking.verified_remote_sha, sha);
                assert_eq!(connection.token(), Some(expected));
                assert_eq!(mints.load(Ordering::Relaxed), if expired { 2 } else { 1 });
            }
        });
    }

    #[test]
    fn a_publication_observes_the_remote_head_once() {
        for existing in [false, true] {
            let commands = exercise_publication(existing, false, false, "example/fixture");
            let mut expected = vec![
                "git ls-remote head",
                "gh pr list",
                "git push",
                "git ls-remote head",
                "gh pr view binding",
            ];
            if existing {
                expected.extend(["gh pr view text", "gh api PATCH"]);
            } else {
                expected.extend(["git ls-remote base", "gh pr create"]);
            }
            expected.sort_unstable();
            assert_eq!(commands, expected, "existing PR: {existing}");
        }
    }

    #[test]
    fn a_pr_that_shows_an_older_head_is_read_again() {
        let commands = exercise_publication(false, true, false, "example/fixture");
        assert_eq!(
            commands
                .iter()
                .filter(|cmd| *cmd == "git ls-remote head")
                .count(),
            3
        );
        assert_eq!(
            commands
                .iter()
                .filter(|cmd| *cmd == "gh pr view binding")
                .count(),
            2
        );
    }

    #[test]
    fn a_failed_target_check_writes_nothing() {
        let commands = exercise_publication(false, false, true, "example/fixture");
        assert_eq!(
            commands,
            ["gh pr list", "git ls-remote base", "git ls-remote head"]
        );
    }

    #[test]
    fn a_renamed_repository_still_publishes() {
        exercise_publication(false, false, false, "new-owner/new-name");
    }

    fn exercise_publication(
        existing: bool,
        stale: bool,
        fail_target: bool,
        pr_repository: &str,
    ) -> Vec<String> {
        use homeboy_core::test_support::EnvVarGuard;
        homeboy_core::test_support::with_isolated_home(|home| {
            let (repo, origin) = publication_repo();
            let path = repo.path();
            let base = homeboy_test_support::git::output(path, &["rev-parse", "main"]);
            if existing {
                git(path, &["push", "origin", "main:refs/heads/feature"]);
            }
            let remote = "https://github.enterprise.test/example/fixture.git";
            git(path, &["remote", "set-url", "origin", remote]);
            git(
                path,
                &[
                    "config",
                    &format!("url.{}.insteadOf", origin.path().display()),
                    remote,
                ],
            );
            std::fs::write(
                path.join("homeboy.json"),
                format!(r#"{{"id":"fixture","remote_url":"{remote}"}}"#),
            )
            .unwrap();
            std::fs::write(path.join(".git/info/exclude"), "homeboy.json\n").unwrap();
            let bin = home.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|dir| dir.join("git"))
                .find(|path| path.is_file())
                .unwrap();
            homeboy_test_support::write_executable(
                &bin.join("git"),
                r#"#!/bin/sh
case " $* " in
  *' ls-remote '*' refs/heads/feature ')
    printf '%s\n' 'git ls-remote head' >> "$TRACE/commands"
    touch "$TRACE/head-started" ;;
  *' ls-remote '*' refs/heads/main ')
    printf '%s\n' 'git ls-remote base' >> "$TRACE/commands"
    if [ "$FAIL_TARGET" = true ]; then
      echo 'fixture target unavailable' >&2; exit 1
    fi ;;
  *' push '*) printf '%s\n' 'git push' >> "$TRACE/commands" ;;
esac
exec "$REAL_GIT" "$@"
"#,
                0o755,
            )
            .unwrap();
            homeboy_test_support::write_executable(&bin.join("gh"), r#"#!/bin/sh
set -eu
url=https://github.enterprise.test/$PR_REPOSITORY/pull/1
case "$1 ${2:-}" in
  '--version '|'auth status') ;;
  'pr list')
    echo 'gh pr list' >> "$TRACE/commands"
    # Require the target read to start even while lookup is blocked.
    for i in $(seq 100); do
      [ ! -f "$TRACE/head-started" ] || break
      sleep .05
    done
    test -f "$TRACE/head-started"
    if [ "$EXISTING" = true ]; then
      printf '[{"number":1,"title":"Operator title","url":"%s","state":"OPEN","isDraft":false,"baseRefName":"main","headRefName":"feature"}]\n' "$url"
    else
      echo '[]'
    fi ;;
  'pr create') echo 'gh pr create' >> "$TRACE/commands"; echo "$url" ;;
  'api -X')
    test "$3" = PATCH
    echo 'gh api PATCH' >> "$TRACE/commands"
    printf '{"html_url":"%s"}\n' "$url" ;;
  'pr view')
    case "$*" in
      *headRefOid,headRepository,headRepositoryOwner)
        echo 'gh pr view binding' >> "$TRACE/commands"
        ref=feature
        if [ "$STALE" = true ] && [ ! -f "$TRACE/stale-returned" ]; then
          touch "$TRACE/stale-returned"; ref=main
        fi
        sha=$("$REAL_GIT" --git-dir="$ORIGIN" rev-parse "refs/heads/$ref")
        printf '{"url":"%s","baseRefName":"main","headRefName":"feature","headRefOid":"%s","headRepository":{"name":"%s"},"headRepositoryOwner":{"login":"%s"}}\n' "$url" "$sha" "${PR_REPOSITORY#*/}" "${PR_REPOSITORY%/*}" ;;
      *)
        echo 'gh pr view text' >> "$TRACE/commands"
        printf '{"url":"%s","title":"Operator title","body":"Operator body"}\n' "$url" ;;
    esac ;;
  *) echo "unexpected gh command: $*" >&2; exit 1 ;;
esac
"#, 0o755).unwrap();
            let _path = EnvVarGuard::set(
                "PATH",
                std::env::join_paths(
                    std::iter::once(bin)
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            );
            let _real_git = EnvVarGuard::set("REAL_GIT", real_git);
            let _trace = EnvVarGuard::set("TRACE", home.path());
            let _origin = EnvVarGuard::set("ORIGIN", origin.path());
            let _existing = EnvVarGuard::set("EXISTING", existing.to_string());
            let _stale = EnvVarGuard::set("STALE", stale.to_string());
            let _fail = EnvVarGuard::set("FAIL_TARGET", fail_target.to_string());
            let _pr_repository = EnvVarGuard::set("PR_REPOSITORY", pr_repository);
            let before = homeboy_test_support::git::head(path);
            let mut options = super::super::tests::options();
            options.path = path.display().to_string();
            options.verified_base_sha = Some(base);
            options.cook_form_title = Some("Proposed title".into());
            let result = super::super::finalize_pr(options);
            if fail_target {
                let error = result.unwrap_err();
                assert!(
                    error.message.contains("fixture target unavailable"),
                    "{error:?}"
                );
                assert_eq!(homeboy_test_support::git::head(path), before);
                assert!(!homeboy_test_support::git::GitFixture::new(origin.path())
                    .execute(&["show-ref", "--verify", "refs/heads/feature"])
                    .status
                    .success());
            } else {
                let report = result.unwrap();
                let binding = report.publication_proof.binding.unwrap();
                assert_eq!(binding.remote_sha, binding.pr_head_sha);
                assert_eq!(binding.repository, pr_repository);
            }
            let mut commands: Vec<_> = std::fs::read_to_string(home.path().join("commands"))
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            commands.sort_unstable();
            commands
        })
    }

    fn upstream(path: &std::path::Path) -> Result<String> {
        run_git_trimmed(path, &["rev-parse", "--symbolic-full-name", "@{upstream}"])
    }

    #[test]
    fn owner_policy_routes_real_publication_and_persists_coordinates() {
        homeboy_core::test_support::with_isolated_home(|_| {
            for (owner, expected_route, expected_remote, expected_head) in [
                ("eXtRa-ChIlL", "direct", "origin", "feature"),
                ("WordPress", "fork", "chubes4", "chubes4:feature"),
            ] {
                let (repo, origin) = publication_repo();
                let fork = tempfile::tempdir().unwrap();
                git(fork.path(), &["init", "--bare", "-b", "main"]);
                let base_url = format!("https://github.com/{owner}/reprint.git");
                let fork_url = "https://github.com/chubes4/reprint.git";
                git(repo.path(), &["remote", "set-url", "origin", &base_url]);
                git(repo.path(), &["remote", "add", "chubes4", fork_url]);
                for (url, destination) in [(&*base_url, origin.path()), (fork_url, fork.path())] {
                    git(
                        repo.path(),
                        &[
                            "config",
                            &format!("url.{}.pushInsteadOf", destination.display()),
                            url,
                        ],
                    );
                }
                homeboy_core::defaults::save_config(&homeboy_core::defaults::HomeboyConfig {
                    git_hosts: std::collections::HashMap::from([(
                        "github.com".into(),
                        homeboy_core::defaults::GitHostConfig {
                            direct_owners: Some(vec!["Extra-Chill".into()]),
                            fork_owner: Some("chubes4".into()),
                            ..Default::default()
                        },
                    )]),
                    ..Default::default()
                })
                .unwrap();
                let path = repo.path().to_str().unwrap();
                let mut connection = publication_connection(path, true).unwrap();
                let route = connection.route.clone().unwrap();
                assert_eq!(route.route, expected_route);
                assert_eq!(route.push_remote, expected_remote);
                assert_eq!(route.pr_head("feature"), expected_head);
                let sha = homeboy_test_support::git::output(path, &["rev-parse", "HEAD"]);
                let tracking = RealAgentTaskPrFinalizationBackend
                    .push_branch(&mut connection, path, &sha, "feature", None)
                    .unwrap();
                assert_eq!(tracking.remote, expected_remote);
                assert_eq!(
                    remote_branch_head(&connection, path, "feature")
                        .unwrap()
                        .as_deref(),
                    Some(sha.as_str())
                );
                assert_eq!(
                    upstream(repo.path()).unwrap(),
                    format!("refs/remotes/{expected_remote}/feature")
                );
                let untouched = if expected_route == "fork" {
                    origin.path()
                } else {
                    fork.path()
                };
                assert!(!homeboy_test_support::git::GitFixture::new(untouched)
                    .execute(&["show-ref", "--verify", "refs/heads/feature"])
                    .status
                    .success());
                let mut intent = super::super::build_pr_publication_intent(
                    &super::super::tests::options(),
                    "feature",
                    &[],
                    &base("main", &sha),
                );
                intent.target.publication_route = Some(route.clone());
                let proof = super::super::publication_proof(
                    &intent,
                    "published",
                    "create",
                    None,
                    None,
                    Some(tracking),
                    None,
                );
                let value = serde_json::to_value(proof).unwrap();
                assert_eq!(
                    value["target"]["publication_route"]["route"],
                    expected_route
                );
                assert_eq!(
                    value["target"]["publication_route"]["head_repository"],
                    route.head_repository
                );
            }
        });
    }

    #[test]
    fn live_publication_base_uses_configured_git_transport() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (repo, origin) = publication_repo();
            let transport = repo.path().join("fixture-ssh");
            let upload_pack =
                homeboy_engine_primitives::shell::quote_path(&origin.path().to_string_lossy());
            homeboy_test_support::write_executable(
                &transport,
                format!("#!/bin/sh\nexec git upload-pack {upload_pack}\n"),
                0o755,
            )
            .unwrap();
            let host = "github.enterprise.test";
            git(
                repo.path(),
                &[
                    "remote",
                    "set-url",
                    "origin",
                    &format!("git@{host}:Extra-Chill/homeboy.git"),
                ],
            );
            homeboy_core::defaults::save_config(&homeboy_core::defaults::HomeboyConfig {
                github_hosts: std::collections::HashMap::from([(
                    host.into(),
                    homeboy_core::component::GithubHostConfig {
                        proxy: None,
                        env: std::collections::HashMap::from([(
                            "GIT_SSH_COMMAND".into(),
                            homeboy_engine_primitives::shell::quote_path(
                                &transport.to_string_lossy(),
                            ),
                        )]),
                    },
                )]),
                ..Default::default()
            })
            .unwrap();

            let mut options = super::super::tests::options();
            options.path = repo.path().display().to_string();
            let expected = homeboy_test_support::git::head(origin.path());
            let target = super::super::target::observe_publication_target(
                &mut RealAgentTaskPrFinalizationBackend,
                &publication_connection(&options.path, false).unwrap(),
                &options,
                "feature",
                "",
                &crate::agent_task::AgentTaskCandidate {
                    excluded_dependency_paths: 0,
                    base_sha: String::new(),
                    candidate_sha: String::new(),
                    tree_sha: String::new(),
                },
                || false,
            )
            .unwrap()
            .target;
            assert_eq!(target.live_sha, Some(expected));
        });
    }

    /// A checkout of a GitHub fork publishes directly to that fork. gh must
    /// target the origin there too: unpinned, it resolves the fork's parent,
    /// so PR numbers and quarantine writes land on someone else's PRs.
    #[test]
    fn every_publication_gh_call_targets_the_checkout_origin() {
        homeboy_core::test_support::with_isolated_home(|home| {
            let (repo, _origin) = publication_repo();
            git(
                repo.path(),
                &[
                    "remote",
                    "set-url",
                    "origin",
                    "https://github.enterprise.test/Extra-Chill/blocks-everywhere.git",
                ],
            );
            let bin = home.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let gh = bin.join("gh");
            std::fs::write(&gh, "#!/bin/sh\nprintf '%s %s' \"$GH_HOST\" \"$GH_REPO\"\n").unwrap();
            std::fs::set_permissions(&gh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let path = std::env::join_paths(
                std::iter::once(bin)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            let _path = homeboy_core::test_support::EnvVarGuard::set("PATH", path);
            let path = repo.path().to_str().unwrap();
            let connection = publication_connection(path, false).unwrap();
            assert_eq!(connection.route.as_ref().unwrap().route, "direct");
            let output = publication_gh_output(&connection, path, &["pr", "view", "139"]).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "github.enterprise.test github.enterprise.test/Extra-Chill/blocks-everywhere"
            );
        });
    }

    #[test]
    fn fork_policy_rejects_missing_owner_missing_remote_and_ambiguous_remote_before_push() {
        let (repo, origin) = publication_repo();
        let path = repo.path().to_str().unwrap();
        git(
            repo.path(),
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/WordPress/reprint.git",
            ],
        );
        let mut hosts = std::collections::HashMap::from([(
            "github.com".into(),
            homeboy_core::defaults::GitHostConfig {
                direct_owners: Some(vec![]),
                ..Default::default()
            },
        )]);
        let base_repo = origin_repository(path).unwrap();
        let error = resolve_publication_route(path, Some(&base_repo), &hosts).unwrap_err();
        assert!(error
            .message
            .contains("set git_hosts.github.com.fork_owner"));
        hosts.get_mut("github.com").unwrap().fork_owner = Some("chubes4".into());
        let error = resolve_publication_route(path, Some(&base_repo), &hosts).unwrap_err();
        assert!(error
            .message
            .contains("gh repo fork WordPress/reprint --clone=false"));
        assert!(error
            .message
            .contains("git remote add chubes4 https://github.com/chubes4/reprint.git"));
        for remote in ["fork", "duplicate"] {
            git(
                repo.path(),
                &[
                    "remote",
                    "add",
                    remote,
                    "git@github.com:chubes4/reprint.git",
                ],
            );
        }
        let error = resolve_publication_route(path, Some(&base_repo), &hosts).unwrap_err();
        assert!(error.message.contains("observed 2"));
        assert!(error.message.contains("git remote remove <duplicate>"));
        assert!(!homeboy_test_support::git::GitFixture::new(origin.path())
            .execute(&["show-ref", "--verify", "refs/heads/feature"])
            .status
            .success());
    }

    pub(crate) fn moved_target_fixture() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        crate::agent_task::AgentTaskCandidate,
    ) {
        let (repo, origin) = publication_repo();
        let root = repo.path();
        let read = |args: &[&str]| homeboy_test_support::git::output(root, args);
        // The candidate and trunk both edit shared.txt in separate hunks: the
        // target delta overlaps the candidate, but the replay is clean.
        let lines = (1..=10).map(|n| format!("line {n}\n")).collect::<String>();
        git(root, &["checkout", "main"]);
        std::fs::write(root.join("shared.txt"), &lines).unwrap();
        git(root, &["add", "shared.txt"]);
        git(root, &["commit", "-m", "shared"]);
        git(root, &["push", "origin", "main"]);
        git(root, &["checkout", "feature"]);
        git(root, &["rebase", "-q", "main"]);
        std::fs::write(
            root.join("shared.txt"),
            lines.replace("line 1\n", "candidate\n"),
        )
        .unwrap();
        git(root, &["commit", "-qam", "candidate edits shared"]);
        let base = read(&["rev-parse", "main"]);
        let candidate = crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: base.clone(),
            candidate_sha: read(&["rev-parse", "HEAD"]),
            tree_sha: read(&["rev-parse", "HEAD^{tree}"]),
        };
        assert!(root.join("old.txt").is_file() && root.join("feature.txt").is_file());
        git(root, &["checkout", "main"]);
        git(root, &["rm", "old.txt"]);
        std::fs::write(
            root.join("shared.txt"),
            lines.replace("line 10\n", "trunk\n"),
        )
        .unwrap();
        git(root, &["add", "shared.txt"]);
        git(
            root,
            &["commit", "-m", "trunk removes candidate dependency"],
        );
        git(root, &["push", "origin", "main"]);
        git(root, &["checkout", "feature"]);
        (repo, origin, candidate)
    }

    #[test]
    fn cook_reverifies_a_moved_target_before_pushing() {
        use super::super::tests::{
            options, successful_gate_proof, successful_lifecycle, MockBackend,
        };
        let (repo, origin, candidate) = moved_target_fixture();
        let root = repo.path();
        let read = |args: &[&str]| homeboy_test_support::git::output(root, args);
        let gate = "test -f old.txt && test -f feature.txt";
        let mut options = options();
        options.path = root.display().to_string();
        options.head = Some("feature".into());
        options.manual_finalization = false;
        options.reverification_skip =
            crate::agent_task_gate::MovedTargetPolicy::Reverify.reverification_skip();
        let base = candidate.base_sha.clone();
        options.verified_base_sha = Some(base.clone());
        options.candidate = Some(candidate.clone());
        options.changed_files = vec!["feature.txt".into(), "shared.txt".into()];
        let mut proof = successful_gate_proof();
        proof.promotion.target.path = Some(options.path.clone());
        proof.promotion.candidate = Some(candidate);
        proof
            .promotion
            .changed_files
            .clone_from(&options.changed_files);
        proof.promotion.provenance["resume_contract"] = serde_json::json!({"gates": {
            "verify": [gate], "hydrate_dependencies": false,
        }});
        // Re-verification records gate progress and telemetry on the attempt
        // (#20300), so the attempt exists and its store owns the ambient roots.
        let _home = homeboy_core::test_support::HomeGuard::new();
        let store =
            crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        store
            .submit_plan_with_runtime_admission(
                &crate::agent_task_scheduler::AgentTaskPlan::new("reverify", Vec::new()),
                &options.run_id,
                |_| Ok(serde_json::json!({})),
            )
            .unwrap();
        let mut backend = MockBackend::default();
        backend.real_git = true;
        backend.lifecycle = Some(successful_lifecycle("openai/gpt-5.6-terra"));
        backend.gate_proof = Some(proof);

        let error = super::super::finalize_pr_with_backend(options.clone(), &mut backend, &store)
            .expect_err("a check that fails on the merged candidate must block publication");
        assert!(error.message.contains("red gates"), "{error}");
        assert!(!backend.created);
        assert!(!homeboy_test_support::git::GitFixture::new(origin.path())
            .execute(&["show-ref", "--verify", "refs/heads/feature"])
            .status
            .success());
        assert!(
            root.join("old.txt").exists(),
            "verification leaves the destination alone"
        );

        git(root, &["checkout", "main"]);
        std::fs::write(root.join("old.txt"), "trunk restored dependency").unwrap();
        git(root, &["add", "old.txt"]);
        git(root, &["commit", "-m", "trunk restores dependency"]);
        git(root, &["push", "origin", "main"]);
        git(root, &["checkout", "feature"]);
        let tip = read(&["rev-parse", "main"]);
        // Trunk moves again while the re-verification runs. The commit is
        // pushed on the tip it was verified against: chasing every merge
        // would starve publication on an active target (#20246).
        let origin_dir = origin.path().display().to_string();
        let moving_gate = format!(
            "{gate} && git --git-dir={origin_dir} update-ref refs/heads/main \
             $(git -c user.name=trunk -c user.email=trunk@example.invalid --git-dir={origin_dir} commit-tree {tip}^{{tree}} -p {tip} -m 'trunk moves again')"
        );
        backend.gate_proof.as_mut().unwrap().promotion.provenance["resume_contract"]["gates"]
            ["verify"] = serde_json::json!([moving_gate]);
        let report = super::super::finalize_pr_with_backend(options, &mut backend, &store)
            .expect("the merged candidate passes on the tip it was verified against");
        assert_ne!(
            homeboy_test_support::git::output(origin.path(), &["rev-parse", "main"]),
            tip,
            "trunk moved during re-verification"
        );
        assert_eq!(
            report
                .review_dossier
                .verified_base
                .as_ref()
                .unwrap()
                .base_move,
            Some(super::super::PublicationBaseMove::Reverified)
        );
        let target = report.publication_intent.target;
        assert_eq!(target.verified_base_sha.as_deref(), Some(base.as_str()));
        assert_eq!(target.publication_base_sha.as_deref(), Some(tip.as_str()));
        assert_eq!(
            target.publication_base_move,
            Some(super::super::PublicationBaseMove::Reverified)
        );
        assert_eq!(report.changed_files, ["feature.txt", "shared.txt"]);
        let published = homeboy_test_support::git::output(origin.path(), &["rev-parse", "feature"]);
        assert_eq!(
            report.publication_proof.publication_sha.as_deref(),
            Some(published.as_str())
        );
        assert_eq!(read(&["rev-parse", &format!("{published}^1")]), tip);
        assert_eq!(read(&["rev-parse", "HEAD"]), published);
        assert_eq!(read(&["status", "--porcelain"]), "");
        assert_eq!(
            read(&["show", &format!("{published}:old.txt")]),
            "trunk restored dependency"
        );
    }

    /// #20389: every way the publication target can move, reconciled through
    /// finalization with real Git into one typed verdict: the recorded move of
    /// a publication, or one delivery blocker code and `cause` per refusal.
    #[test]
    fn finalization_reconciles_every_target_move_into_one_typed_verdict() {
        use super::super::tests::{
            options, successful_gate_proof, successful_lifecycle, MockBackend,
        };
        use super::super::{PublicationBaseMove, TargetMoveRefusal};
        use crate::agent_task_service::CookDeliveryBlockerCode as Code;
        use homeboy_core::cook_status::{CookStatus, GateVerdict};
        use homeboy_core::gate::{HomeboyGateKind, HomeboyGateResult, HomeboyGateStatus};

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Move {
            Unmoved,
            /// `main` gains two commits touching other files, in a clone the
            /// candidate's checkout never fetched (#17610).
            MainDisjoint,
            /// `main` edits the candidate's file in another hunk.
            MainOverlap,
            /// `main` edits the candidate's line.
            MainConflict,
            /// `main` is force-pushed without a commit of the gated base,
            /// touching none of the candidate's files.
            MainRewritten,
            /// Disjoint target advance, with foreign commits under the candidate.
            ForeignUpstream,
            /// The PR head gains a commit touching another file.
            HeadDisjoint,
            /// The PR head gains the candidate's own change.
            HeadContains,
        }
        enum Expect {
            /// Published, recording the move of a moved target.
            Published(Option<PublicationBaseMove>),
            Refused {
                code: Code,
                cause: Option<&'static str>,
                paths: &'static [&'static str],
            },
        }
        let blocked_cause =
            "Lab gate did not execute: [runner.lab_transport_failure] stage admission; retryable";
        let cases = [
            (
                "unmoved",
                Move::Unmoved,
                None,
                Expect::Published(Some(PublicationBaseMove::Unmoved)),
            ),
            (
                "disjoint base branch",
                Move::MainDisjoint,
                None,
                Expect::Published(Some(PublicationBaseMove::Disjoint { target_commits: 2 })),
            ),
            (
                "disjoint PR head",
                Move::HeadDisjoint,
                None,
                Expect::Published(Some(PublicationBaseMove::Disjoint { target_commits: 1 })),
            ),
            (
                "contained PR head",
                Move::HeadContains,
                None,
                Expect::Refused {
                    code: Code::ResolvedExternally,
                    cause: Some("target_move.contained"),
                    paths: &[],
                },
            ),
            (
                "conflict",
                Move::MainConflict,
                None,
                Expect::Refused {
                    code: Code::BaseConflict,
                    cause: Some("target_move.conflict"),
                    paths: &["shared.txt"],
                },
            ),
            (
                "red",
                Move::MainOverlap,
                None,
                Expect::Refused {
                    code: Code::Gate(GateVerdict::GateFailed),
                    cause: Some("target_move.red"),
                    paths: &[],
                },
            ),
            (
                "blocked gate",
                Move::MainOverlap,
                Some(HomeboyGateStatus::Blocked),
                Expect::Refused {
                    code: Code::Gate(GateVerdict::GateEnvironmentUnavailable),
                    cause: Some("target_move.unverifiable"),
                    paths: &[],
                },
            ),
            (
                "operator skip",
                Move::MainOverlap,
                None,
                Expect::Published(Some(PublicationBaseMove::SkippedWithOperatorEvidence)),
            ),
            (
                "CI skip",
                Move::MainOverlap,
                None,
                Expect::Published(Some(PublicationBaseMove::SkippedForPrCi)),
            ),
            // #21285: `--moved-target pr-checks` runs no gate for a clean
            // replay of a green candidate, and changes nothing else.
            (
                "pr-checks",
                Move::MainOverlap,
                None,
                Expect::Published(Some(PublicationBaseMove::SkippedForPrCi)),
            ),
            (
                "pr-checks, conflict",
                Move::MainConflict,
                None,
                Expect::Refused {
                    code: Code::BaseConflict,
                    cause: Some("target_move.conflict"),
                    paths: &["shared.txt"],
                },
            ),
            (
                "pr-checks, contained",
                Move::HeadContains,
                None,
                Expect::Refused {
                    code: Code::ResolvedExternally,
                    cause: Some("target_move.contained"),
                    paths: &[],
                },
            ),
            (
                "pr-checks, rewritten",
                Move::MainRewritten,
                None,
                Expect::Refused {
                    code: Code::Gate(GateVerdict::GateFailed),
                    cause: Some("target_move.red"),
                    paths: &[],
                },
            ),
            (
                "red candidate, pr-checks",
                Move::MainOverlap,
                None,
                Expect::Published(Some(PublicationBaseMove::NotReverified)),
            ),
            (
                "blocked candidate, pr-checks",
                Move::MainOverlap,
                None,
                Expect::Refused {
                    code: Code::Gate(GateVerdict::GateFailed),
                    cause: Some("target_move.red"),
                    paths: &[],
                },
            ),
            (
                "retry on local",
                Move::MainOverlap,
                None,
                Expect::Published(Some(PublicationBaseMove::Reverified)),
            ),
            (
                // A rewrite is never disjoint, even touching other files: its
                // `ahead` fact sends it to re-verification (#20596).
                "disjoint with foreign upstream",
                Move::ForeignUpstream,
                None,
                Expect::Refused {
                    code: Code::ForeignCommits,
                    cause: None,
                    paths: &[],
                },
            ),
            (
                "rewritten",
                Move::MainRewritten,
                None,
                Expect::Refused {
                    code: Code::Gate(GateVerdict::GateFailed),
                    cause: Some("target_move.red"),
                    paths: &[],
                },
            ),
            // #21229: a candidate its own gates rejected runs no gate on the
            // moved target; containment and conflict need none.
            (
                "red candidate, overlap",
                Move::MainOverlap,
                None,
                Expect::Published(Some(PublicationBaseMove::NotReverified)),
            ),
            (
                "red candidate, rewritten",
                Move::MainRewritten,
                None,
                Expect::Published(Some(PublicationBaseMove::NotReverified)),
            ),
            (
                "red candidate, disjoint",
                Move::MainDisjoint,
                None,
                Expect::Published(Some(PublicationBaseMove::Disjoint { target_commits: 2 })),
            ),
            (
                "red candidate, contained",
                Move::HeadContains,
                None,
                Expect::Refused {
                    code: Code::ResolvedExternally,
                    cause: Some("target_move.contained"),
                    paths: &[],
                },
            ),
            (
                "red candidate, conflict",
                Move::MainConflict,
                None,
                Expect::Refused {
                    code: Code::BaseConflict,
                    cause: Some("target_move.conflict"),
                    paths: &["shared.txt"],
                },
            ),
            (
                // Its gates never judged it, so it is not red: gates still run.
                "blocked candidate, overlap",
                Move::MainOverlap,
                None,
                Expect::Refused {
                    code: Code::Gate(GateVerdict::GateFailed),
                    cause: Some("target_move.red"),
                    paths: &[],
                },
            ),
        ];

        let _home = homeboy_core::test_support::HomeGuard::new();
        let store =
            crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        store
            .submit_plan_with_runtime_admission(
                &crate::agent_task_scheduler::AgentTaskPlan::new("reconcile", Vec::new()),
                &options().run_id,
                |_| Ok(serde_json::json!({})),
            )
            .unwrap();
        let lines = (1..=10).map(|n| format!("line {n}\n")).collect::<String>();
        let commit = |root: &std::path::Path, files: &[(&str, &str)], message: &str| {
            for (file, contents) in files {
                std::fs::write(root.join(file), contents).unwrap();
                git(root, &["add", file]);
            }
            git(root, &["commit", "-qm", message]);
        };
        for (name, target_move, injected, expect) in cases {
            let origin = tempfile::tempdir().unwrap();
            git(origin.path(), &["init", "--bare", "-b", "main"]);
            let repo = repo();
            let root = repo.path();
            let read = |args: &[&str]| homeboy_test_support::git::output(root, args);
            git(
                root,
                &["remote", "add", "origin", origin.path().to_str().unwrap()],
            );
            // A unique file keeps this fixture's commits apart from any
            // other test's in the shared Git trace.
            let unique = root.display().to_string();
            commit(
                root,
                &[("shared.txt", &lines), ("unique.txt", &unique)],
                "shared",
            );
            if target_move == Move::MainRewritten {
                commit(root, &[("dropped.txt", "dropped")], "dropped later");
            }
            git(root, &["push", "-q", "-u", "origin", "main"]);
            git(root, &["checkout", "-q", "-b", "feature"]);
            let pr_head = matches!(target_move, Move::HeadDisjoint | Move::HeadContains);
            if pr_head {
                commit(root, &[("feature.txt", "feature")], "pr head");
                git(root, &["push", "-q", "origin", "feature"]);
            }
            let gated_base = if pr_head {
                read(&["rev-parse", "HEAD"])
            } else {
                read(&["rev-parse", "main"])
            };
            if target_move == Move::ForeignUpstream {
                commit(root, &[("upstream.txt", "upstream")], "foreign upstream");
                git(root, &["push", "-q", "origin", "HEAD:refs/heads/upstream"]);
                git(root, &["fetch", "-q", "origin"]);
            }
            let own_change = lines.replace("line 1\n", "cook\n");
            commit(
                root,
                &[("cook.txt", "cook"), ("shared.txt", &own_change)],
                "cook",
            );
            let candidate = crate::agent_task::AgentTaskCandidate {
                excluded_dependency_paths: 0,
                base_sha: gated_base.clone(),
                candidate_sha: read(&["rev-parse", "HEAD"]),
                tree_sha: read(&["rev-parse", "HEAD^{tree}"]),
            };
            let other = tempfile::tempdir().unwrap();
            let in_other = |branch: &str, files: &[(&str, &str)]| {
                git(
                    other.path(),
                    &["clone", "-q", origin.path().to_str().unwrap(), "."],
                );
                git(other.path(), &["config", "user.email", "other@example.com"]);
                git(other.path(), &["config", "user.name", "Other"]);
                git(other.path(), &["checkout", "-q", branch]);
                commit(other.path(), files, "target moves");
                git(other.path(), &["push", "-q", "origin", branch]);
            };
            match target_move {
                Move::Unmoved => {}
                Move::MainDisjoint | Move::ForeignUpstream => {
                    git(
                        other.path(),
                        &["clone", "-q", origin.path().to_str().unwrap(), "."],
                    );
                    git(other.path(), &["config", "user.email", "other@example.com"]);
                    git(other.path(), &["config", "user.name", "Other"]);
                    commit(other.path(), &[("one.txt", "one")], "one");
                    commit(other.path(), &[("two.txt", "two")], "two");
                    git(other.path(), &["push", "-q", "origin", "main"]);
                }
                Move::MainOverlap => in_other(
                    "main",
                    &[("shared.txt", &lines.replace("line 10\n", "trunk\n"))],
                ),
                Move::MainConflict => in_other(
                    "main",
                    &[("shared.txt", &lines.replace("line 1\n", "trunk\n"))],
                ),
                Move::MainRewritten => {
                    git(
                        other.path(),
                        &["clone", "-q", origin.path().to_str().unwrap(), "."],
                    );
                    git(other.path(), &["config", "user.email", "other@example.com"]);
                    git(other.path(), &["config", "user.name", "Other"]);
                    git(other.path(), &["reset", "-q", "--hard", "HEAD^"]);
                    commit(other.path(), &[("one.txt", "one")], "rewritten");
                    git(other.path(), &["push", "-q", "--force", "origin", "main"]);
                }
                Move::HeadDisjoint => in_other("feature", &[("pr.txt", "pr")]),
                Move::HeadContains => in_other(
                    "feature",
                    &[
                        ("cook.txt", "cook"),
                        ("shared.txt", &own_change),
                        ("pr.txt", "pr"),
                    ],
                ),
            }
            let live_branch = if pr_head { "feature" } else { "main" };
            let live =
                homeboy_test_support::git::output(origin.path(), &["rev-parse", live_branch]);

            let mut options = options();
            options.path = root.display().to_string();
            options.head = Some("feature".into());
            options.manual_finalization = false;
            options.verified_base_sha = Some(gated_base.clone());
            options.candidate = Some(candidate.clone());
            options.changed_files = vec!["cook.txt".into(), "shared.txt".into()];
            options.review_dossier.verified_base = Some(
                crate::agent_task_review_dossier::AgentTaskReviewVerifiedBase {
                    branch: "main".into(),
                    sha: gated_base.clone(),
                    publication_sha: None,
                    behind_by: None,
                    base_move: None,
                },
            );
            use super::super::PublicationReverificationSkip;
            options.reverification_skip = match name {
                "operator skip" => Some(PublicationReverificationSkip::OperatorEvidence(
                    "Observed acceptance check".into(),
                )),
                "CI skip" => Some(PublicationReverificationSkip::PrCi),
                _ if name.contains("pr-checks") => {
                    crate::agent_task_gate::MovedTargetPolicy::PrChecks.reverification_skip()
                }
                _ => crate::agent_task_gate::MovedTargetPolicy::Reverify.reverification_skip(),
            };
            let mut proof = successful_gate_proof();
            proof.promotion.target.path = Some(options.path.clone());
            proof.promotion.candidate = Some(candidate.clone());
            proof
                .promotion
                .changed_files
                .clone_from(&options.changed_files);
            // A gate that runs fails: only a re-verification may run one.
            proof.promotion.provenance["resume_contract"] = serde_json::json!({"gates": {
                "verify": ["false"], "hydrate_dependencies": false,
            }});
            if name == "retry on local" {
                proof.promotion.provenance["resume_contract"]["gates"] = serde_json::json!({
                    "verify": ["true"], "hydrate_dependencies": false,
                    "gate_environment": {"lab_runner": "unavailable-runner"},
                });
                options.reverification = Some(crate::agent_task_service::CookRegateInputs {
                    placement: Some(
                        homeboy_control_plane_contract::ControlPlaneGatePlacement::Local,
                    ),
                    ..Default::default()
                });
            }
            let red = name.starts_with("red candidate");
            if red || name.starts_with("blocked candidate") {
                options.gate_failed_draft = true;
                let gate = &mut proof.promotion.deterministic_gates[0];
                gate.status = crate::agent_task_gate::AgentTaskGateStatus::Failed;
                gate.exit_code = 1;
                if !red {
                    gate.failure_evidence = Some(
                        serde_json::from_value(serde_json::json!({
                            "classification": "environment", "summary": "missing tool",
                            "command": "cargo test", "exit_code": 1, "agent_feedback": "",
                        }))
                        .unwrap(),
                    );
                }
                proof.promotion.status =
                    crate::agent_task_promotion::AgentTaskPromotionStatus::Gate(
                        GateVerdict::GateFailed,
                    );
                proof.promotion.gate_results = proof.promotion.gate_outcome().gate_results;
            }
            let original_gates = proof.promotion.gate_results.clone();
            let mut backend = MockBackend::default();
            backend.real_git = true;
            backend.lifecycle = Some(successful_lifecycle("openai/gpt-5.6-terra"));
            backend.gate_proof = Some(proof);
            backend.reverified_gates = injected.map(|status| {
                vec![HomeboyGateResult::new(
                    "gate-1",
                    "1-verify-0924c888.txt",
                    HomeboyGateKind::Command,
                    status,
                )
                .summary(format!(
                    "{blocked_cause}; {}",
                    crate::agent_task_gate::NON_EXECUTION_NEXT_STEP
                ))]
            });
            if matches!(target_move, Move::HeadDisjoint | Move::HeadContains) {
                backend.existing_pr = Some(super::super::tests::open_pr());
            }
            let trace = other.path().join("git.trace");
            let result = {
                let _trace = homeboy_core::test_support::EnvVarGuard::set("GIT_TRACE", &trace);
                super::super::finalize_pr_with_backend(options, &mut backend, &store)
            };
            if name == "red" {
                let trace = std::fs::read_to_string(trace).unwrap();
                assert_eq!(
                    trace
                        .lines()
                        .filter(|line| line.contains("built-in: git merge-tree")
                            && line.contains(&live))
                        .count(),
                    1,
                    "{trace}"
                );
            }
            let remote_feature = || {
                String::from_utf8_lossy(
                    &homeboy_test_support::git::GitFixture::new(origin.path())
                        .execute(&["rev-parse", "--verify", "-q", "refs/heads/feature"])
                        .stdout,
                )
                .trim()
                .to_string()
            };
            match expect {
                Expect::Published(base_move) => {
                    let report = result.unwrap_or_else(|error| panic!("{name}: {error}"));
                    assert_eq!(
                        report.publication_intent.target.publication_base_move, base_move,
                        "{name}"
                    );
                    if red {
                        assert_eq!(report.status, CookStatus::DraftPublished, "{name}");
                        assert_eq!(report.proof.gates, original_gates, "{name}");
                    } else {
                        assert_eq!(report.status, CookStatus::ReviewReady, "{name}");
                    }
                    let published =
                        homeboy_test_support::git::output(origin.path(), &["rev-parse", "feature"]);
                    assert_eq!(
                        read(&["rev-parse", &format!("{published}^1")]),
                        live,
                        "{name}: published on the live target"
                    );
                    assert_eq!(
                        read(&["show", &format!("{published}:cook.txt")]),
                        "cook",
                        "{name}"
                    );
                    let body = backend.body();
                    if name == "operator skip" {
                        assert!(
                            body.contains("infrastructure blocked; operator evidence supplied"),
                            "{body}"
                        );
                        assert!(body.contains("Observed acceptance check"), "{body}");
                    }
                    if base_move == Some(PublicationBaseMove::SkippedForPrCi) {
                        assert_eq!(report.proof.gates, original_gates, "{name}");
                        assert!(
                            body.contains(
                                "re-verified: skipped (left to the pull request's checks)"
                            ),
                            "{body}"
                        );
                    }
                    if base_move == Some(PublicationBaseMove::Unmoved) {
                        assert!(body.contains("unchanged."), "{body}");
                        assert!(!body.contains("re-verified"), "{body}");
                    } else {
                        assert!(body.contains("re-verified: "), "{body}");
                    }
                }
                Expect::Refused { code, cause, paths } => {
                    let error = result.expect_err(name);
                    assert_eq!(Code::of_error(&error), Some(code), "{name}: {error}");
                    let refusal = TargetMoveRefusal::of_error(&error);
                    assert_eq!(
                        refusal.as_ref().map(|refusal| refusal.cause.as_str()),
                        cause,
                        "{name}: {error}"
                    );
                    if let Some(refusal) = refusal {
                        assert_eq!(refusal.paths, paths, "{name}");
                        assert_eq!(refusal.branch, live_branch, "{name}");
                        assert_eq!(refusal.tip, live, "{name}");
                    }
                    let expected_status = match code {
                        Code::ResolvedExternally => CookStatus::Superseded,
                        Code::Gate(verdict) => CookStatus::Gate(verdict),
                        _ => CookStatus::Blocked,
                    };
                    assert_eq!(code.cook_status(), expected_status, "{name}");
                    assert!(!backend.created, "{name}");
                    if pr_head {
                        assert_eq!(remote_feature(), live, "{name}: nothing pushed");
                    } else {
                        assert!(remote_feature().is_empty(), "{name}: nothing pushed");
                    }
                    if injected == Some(HomeboyGateStatus::Blocked) {
                        assert!(error.message.contains(blocked_cause), "{error}");
                        assert_eq!(error.details["blocked_gates"][0]["reason"], blocked_cause);
                        assert_eq!(error.retryable, Some(true));
                    }
                }
            }
        }
    }

    /// #20361: a Cook gated on an existing PR head whose head and base branch
    /// both moved is re-verified on the live PR head, keeps it as the first
    /// parent, and scopes its replayed gates from it, never from `main`.
    #[test]
    fn pr_head_cook_reverifies_on_the_moved_pr_head_not_the_base_branch() {
        use super::super::tests::{
            options, successful_gate_proof, successful_lifecycle, MockBackend,
        };

        let (repo, origin) = publication_repo();
        let root = repo.path();
        let read = |args: &[&str]| homeboy_test_support::git::output(root, args);
        // The Cook and the PR head's new commit both edit feature.txt in
        // separate hunks, so the PR head delta overlaps the candidate.
        let lines = (1..=10).map(|n| format!("line {n}\n")).collect::<String>();
        std::fs::write(root.join("feature.txt"), &lines).unwrap();
        git(root, &["commit", "-qam", "feature lines"]);
        git(root, &["push", "origin", "feature"]);
        let gated_head = read(&["rev-parse", "feature"]);
        std::fs::write(root.join("cook.txt"), "cook").unwrap();
        std::fs::write(
            root.join("feature.txt"),
            lines.replace("line 1\n", "cook\n"),
        )
        .unwrap();
        git(root, &["add", "cook.txt", "feature.txt"]);
        git(root, &["commit", "-m", "cook"]);
        let candidate = crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: gated_head.clone(),
            candidate_sha: read(&["rev-parse", "HEAD"]),
            tree_sha: read(&["rev-parse", "HEAD^{tree}"]),
        };

        let other = tempfile::tempdir().unwrap();
        git(
            other.path(),
            &["clone", origin.path().to_str().unwrap(), "."],
        );
        git(other.path(), &["config", "user.email", "test@example.com"]);
        git(other.path(), &["config", "user.name", "Test"]);
        for (branch, file) in [("feature", "pr.txt"), ("main", "main.txt")] {
            git(other.path(), &["checkout", branch]);
            std::fs::write(other.path().join(file), file).unwrap();
            if branch == "feature" {
                std::fs::write(
                    other.path().join("feature.txt"),
                    lines.replace("line 10\n", "pr\n"),
                )
                .unwrap();
                git(other.path(), &["add", "feature.txt"]);
            }
            git(other.path(), &["add", file]);
            git(other.path(), &["commit", "-m", file]);
            git(other.path(), &["push", "origin", branch]);
        }
        let live_head = homeboy_test_support::git::output(origin.path(), &["rev-parse", "feature"]);

        let scope = tempfile::tempdir().unwrap();
        let scope_file = scope.path().join("changed-since");
        let gate = format!(
            "test -f pr.txt && test -f cook.txt && test ! -f main.txt && \
             echo __HOMEBOY_COOK_BASE_SHA__ > {}",
            scope_file.display()
        );
        let mut options = options();
        options.path = root.display().to_string();
        options.head = Some("feature".into());
        options.manual_finalization = false;
        options.verified_base_sha = Some(gated_head.clone());
        options.candidate = Some(candidate.clone());
        options.changed_files = vec!["cook.txt".into(), "feature.txt".into()];
        let mut proof = successful_gate_proof();
        proof.promotion.target.path = Some(options.path.clone());
        proof.promotion.candidate = Some(candidate);
        proof
            .promotion
            .changed_files
            .clone_from(&options.changed_files);
        proof.promotion.provenance["resume_contract"] = serde_json::json!({"gates": {
            "verify": [gate], "hydrate_dependencies": false,
        }});
        let _home = homeboy_core::test_support::HomeGuard::new();
        let store =
            crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        store
            .submit_plan_with_runtime_admission(
                &crate::agent_task_scheduler::AgentTaskPlan::new("reverify", Vec::new()),
                &options.run_id,
                |_| Ok(serde_json::json!({})),
            )
            .unwrap();
        let mut backend = MockBackend::default();
        backend.real_git = true;
        backend.lifecycle = Some(successful_lifecycle("openai/gpt-5.6-terra"));
        backend.gate_proof = Some(proof);

        backend.existing_pr = Some(super::super::tests::open_pr());

        let report = super::super::finalize_pr_with_backend(options, &mut backend, &store)
            .expect("the candidate re-verified on the moved PR head publishes");
        let target = report.publication_intent.target;
        assert_eq!(
            target.verified_base_sha.as_deref(),
            Some(gated_head.as_str())
        );
        assert_eq!(
            target.publication_base_sha.as_deref(),
            Some(live_head.as_str())
        );
        assert_eq!(target.publication_base_behind_by, Some(1));
        assert_eq!(
            target.publication_base_move,
            Some(super::super::PublicationBaseMove::Reverified)
        );
        assert_eq!(report.changed_files, ["cook.txt", "feature.txt"]);
        let published = homeboy_test_support::git::output(origin.path(), &["rev-parse", "feature"]);
        assert_eq!(read(&["rev-parse", &format!("{published}^1")]), live_head);
        assert_eq!(
            std::fs::read_to_string(&scope_file).unwrap().trim(),
            live_head,
            "the replayed lint gate is scoped from the PR head, not main"
        );
    }

    #[test]
    fn manual_finalization_republishes_same_head_without_lifecycle_writes() {
        let (repo, _origin) = publication_repo();
        let path = repo.path().to_str().unwrap();
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
        let mut options = super::super::tests::options();
        options.path = path.into();
        options.manual_finalization = true;
        options.head = Some("feature".into());
        options.verified_base_sha = Some(homeboy_test_support::git::output(
            path,
            &["rev-parse", "HEAD^"],
        ));
        options.verified_candidate_tree = Some(homeboy_test_support::git::output(
            path,
            &["rev-parse", "HEAD^{tree}"],
        ));
        options.changed_files = vec!["feature.txt".into()];
        let run_id = options.run_id.clone();
        let mut backend = super::super::tests::MockBackend::default();
        backend.real_git = true;
        backend.branch = "feature".into();
        let first =
            super::super::finalize_pr_with_backend(options.clone(), &mut backend, &store).unwrap();
        backend.existing_pr = Some(AgentTaskPrRef {
            number: first.pr_number.unwrap(),
            url: first.pr_url.clone().unwrap(),
            is_draft: false,
        });
        let second = super::super::finalize_pr_with_backend(options, &mut backend, &store).unwrap();
        assert_eq!(first.status.as_str(), "review_ready");
        assert_eq!(second.status.as_str(), "review_ready");
        assert_eq!(first.pr_number, second.pr_number);
        assert_eq!(first.pr_url, second.pr_url);
        let first_sha = first
            .publication_proof
            .git_identity
            .unwrap()
            .commit_sha
            .unwrap();
        let second_sha = second
            .publication_proof
            .git_identity
            .unwrap()
            .commit_sha
            .unwrap();
        assert_eq!(first_sha, second_sha);
        assert_eq!(backend.create_calls, 1);
        assert!(
            store.read_record(&run_id).is_err(),
            "manual publication must not create lifecycle records"
        );
    }

    #[test]
    fn publishes_gated_tree_reproducibly_and_leaves_pr_open_on_read_failure() {
        let (repo, _origin) = publication_repo();
        let path = repo.path().to_str().unwrap();
        let base = homeboy_test_support::git::output(path, &["rev-parse", "HEAD^"]);
        let candidate_sha = homeboy_test_support::git::output(path, &["rev-parse", "HEAD"]);
        let tree = homeboy_test_support::git::output(path, &["rev-parse", "HEAD^{tree}"]);
        // Destination bytes are not publication input.
        std::fs::write(repo.path().join("unrelated"), "do not publish").unwrap();
        let mut options = super::super::tests::options();
        options.path = path.into();
        options.head = Some("fix/cook".into());
        options.verified_base_sha = Some(base.clone());
        options.candidate = Some(crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: base.clone(),
            candidate_sha,
            tree_sha: tree.clone(),
        });
        options.changed_files = vec!["feature.txt".into()];
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
        let mut backend = super::super::tests::MockBackend::default();
        backend.real_git = true;
        let first =
            super::super::finalize_pr_with_backend(options.clone(), &mut backend, &store).unwrap();
        assert!(backend.created);
        let sha = first
            .publication_proof
            .git_identity
            .unwrap()
            .commit_sha
            .unwrap();
        assert_eq!(
            homeboy_test_support::git::output(path, &["rev-parse", &format!("{sha}^{{tree}}")]),
            tree
        );
        assert_eq!(
            homeboy_test_support::git::output(path, &["rev-parse", &format!("{sha}^")]),
            base
        );
        backend.existing_pr = Some(AgentTaskPrRef {
            number: 123,
            url: "https://example.test/pr/123".into(),
            is_draft: false,
        });
        let second =
            super::super::finalize_pr_with_backend(options.clone(), &mut backend, &store).unwrap();
        assert_eq!(
            second
                .publication_proof
                .git_identity
                .unwrap()
                .commit_sha
                .as_deref(),
            Some(sha.as_str())
        );
        backend.read_failure = true;
        let error =
            super::super::finalize_pr_with_backend(options, &mut backend, &store).unwrap_err();
        assert_eq!(error.retryable, Some(true));
        assert!(error
            .message
            .contains("homeboy agent-task recover cook-3678"));
        assert!(!backend.existing_pr.unwrap().is_draft);
        assert_eq!(
            std::fs::read_to_string(repo.path().join("unrelated")).unwrap(),
            "do not publish"
        );
    }

    /// #17874: a promoted candidate is staged in the destination. Publishing
    /// it leaves the destination clean at the pushed head, so a follow-up
    /// Cook can attribute the worktree and removal is safe. #17346: a
    /// candidate that merged trunk publishes that merge, not a flat tree.
    #[test]
    fn publishing_a_staged_candidate_leaves_the_destination_clean_at_the_pushed_head() {
        let (repo, _origin) = publication_repo();
        let path = repo.path().to_str().unwrap();
        let base = homeboy_test_support::git::output(path, &["rev-parse", "HEAD"]);
        let trunk = homeboy_test_support::git::output(
            path,
            &[
                "commit-tree",
                &format!("{base}^{{tree}}"),
                "-p",
                &base,
                "-m",
                "trunk moved",
            ],
        );
        std::fs::write(repo.path().join("feature.txt"), "candidate").unwrap();
        std::fs::write(repo.path().join("added.txt"), "added").unwrap();
        git(repo.path(), &["add", "-A"]);
        let mut backend = RealAgentTaskPrFinalizationBackend;

        homeboy_core::git::record_pending_merge(repo.path(), &[trunk.clone()]).unwrap();
        let (candidate, _) = backend.prepare_manual_candidate(path, &base).unwrap();
        let dates = backend.candidate_dates(path, &base).unwrap();
        let published = backend
            .publish_tree(
                &PublicationConnection::default(),
                path,
                &candidate,
                &base,
                Some("feature"),
                "publish",
                &dates,
            )
            .unwrap();
        let tracking = backend
            .push_branch(
                &mut publication_connection(path, true).unwrap(),
                path,
                &published,
                "feature",
                None,
            )
            .unwrap();

        assert_eq!(
            homeboy_test_support::git::output(
                path,
                &[
                    "rev-parse",
                    &format!("{published}^1"),
                    &format!("{published}^2")
                ]
            ),
            format!("{base}\n{trunk}")
        );
        assert_eq!(
            homeboy_test_support::git::output(path, &["status", "--porcelain"]),
            ""
        );
        assert!(!homeboy_test_support::git::GitFixture::new(Path::new(path))
            .execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"])
            .status
            .success());
        assert_eq!(
            homeboy_test_support::git::output(path, &["rev-parse", "HEAD"]),
            published
        );
        assert_eq!(tracking.verified_remote_sha, published);
    }

    /// A destination holding work the publication does not carry stays put.
    #[test]
    fn publishing_onto_a_newer_base_preserves_unpublished_operator_work() {
        let shared = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n7\n8\n{last}\n");
        // What the operator did on top of the staged candidate.
        for operator in [
            "committed",
            "staged",
            "unstaged",
            "untracked",
            "staged-then-undone",
        ] {
            let (repo, _origin) = publication_repo();
            let root = repo.path();
            let path = root.to_str().unwrap();
            let output = |args: &[&str]| homeboy_test_support::git::output(path, args);
            let write = |name: &str, contents: &str| {
                std::fs::write(root.join(name), contents).unwrap();
            };
            git(root, &["checkout", "-q", "--detach", "main"]);
            write("shared.txt", &shared("base", "base"));
            write("notes.txt", "base");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "base"]);
            let base = output(&["rev-parse", "HEAD"]);
            write("shared.txt", &shared("upstream", "base"));
            write("upstream.txt", "upstream");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "upstream"]);
            write("shared.txt", &shared("upstream", "candidate"));
            git(root, &["commit", "-qam", "re-verified publication"]);
            let published = output(&["rev-parse", "HEAD"]);
            // The promoted candidate is staged in the destination on the old base.
            git(root, &["checkout", "-q", "-B", "feature", &base]);
            write("shared.txt", &shared("base", "candidate"));
            git(root, &["add", "shared.txt"]);
            match operator {
                "committed" => {
                    write("notes.txt", "operator");
                    git(root, &["add", "notes.txt"]);
                    git(root, &["commit", "-qm", "operator work"]);
                }
                "staged" | "staged-then-undone" => {
                    write("notes.txt", "operator");
                    git(root, &["add", "notes.txt"]);
                    if operator == "staged-then-undone" {
                        write("notes.txt", "base");
                    }
                }
                "unstaged" => write("notes.txt", "operator"),
                "untracked" => write("operator.txt", "operator"),
                _ => {}
            }
            let state = || {
                (
                    output(&["rev-parse", "HEAD"]),
                    output(&["status", "--porcelain"]),
                    output(&["diff", "HEAD"]),
                    output(&["diff", "--cached"]),
                )
            };
            let before = state();

            let tracking = RealAgentTaskPrFinalizationBackend
                .push_branch(
                    &mut publication_connection(path, true).unwrap(),
                    path,
                    &published,
                    "feature",
                    None,
                )
                .unwrap();

            assert_eq!(tracking.verified_remote_sha, published);
            assert!(tracking.worktree_warning.unwrap().contains("local changes"));
            assert_eq!(state(), before, "{operator}");
            if operator == "untracked" {
                assert_eq!(
                    std::fs::read_to_string(root.join("operator.txt")).unwrap(),
                    "operator"
                );
            }
        }
    }

    #[test]
    fn pushed_branch_tracks_verified_remote_head_whatever_the_prior_upstream() {
        // A single-branch clone's fetch refspec covers only its default
        // branch; the published branch still gets an upstream. A stale base
        // upstream is replaced; an already-correct upstream is preserved.
        for setup in ["none", "single-branch", "stale-base", "already-correct"] {
            let (repo, _origin) = publication_repo();
            let path = repo.path().to_str().unwrap().to_string();
            match setup {
                "single-branch" => git(
                    repo.path(),
                    &[
                        "config",
                        "remote.origin.fetch",
                        "+refs/heads/main:refs/remotes/origin/main",
                    ],
                ),
                "stale-base" => git(
                    repo.path(),
                    &["branch", "--set-upstream-to", "origin/main", "feature"],
                ),
                "already-correct" => {
                    git(repo.path(), &["push", "-u", "origin", "feature"]);
                    std::fs::write(repo.path().join("second.txt"), "second").unwrap();
                    git(repo.path(), &["add", "second.txt"]);
                    git(repo.path(), &["commit", "-m", "second feature commit"]);
                }
                _ => {}
            }
            let commit_sha = homeboy_test_support::git::output(&path, &["rev-parse", "HEAD"]);

            let live = RealAgentTaskPrFinalizationBackend
                .publication_head_sha(
                    &publication_connection(&path, true).unwrap(),
                    &path,
                    "feature",
                )
                .unwrap();
            let tracking = RealAgentTaskPrFinalizationBackend
                .push_branch(
                    &mut publication_connection(&path, true).unwrap(),
                    &path,
                    &commit_sha,
                    "feature",
                    live.as_deref(),
                )
                .expect("branch published");

            assert_eq!(
                upstream(repo.path()).unwrap(),
                "refs/remotes/origin/feature",
                "{setup}"
            );
            assert_eq!(tracking.local_branch, "feature");
            assert_eq!(tracking.remote, "origin");
            assert_eq!(tracking.upstream_ref, "refs/remotes/origin/feature");
            assert_eq!(tracking.verified_remote_sha, commit_sha, "{setup}");
            assert_eq!(
                homeboy_test_support::git::output(&path, &["rev-parse", "@{upstream}"]),
                commit_sha,
                "{setup}"
            );
        }
    }

    #[test]
    fn a_failed_upstream_setting_does_not_stop_publication() {
        const CHILD: &str = "HOMEBOY_TEST_PUBLICATION_CONFIG_LOCK";
        if std::env::var_os(CHILD).is_none() {
            // Run this test in isolation so we can assert on its stderr.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!(
                        "{}::a_failed_upstream_setting_does_not_stop_publication",
                        module_path!().split_once("::").unwrap().1
                    ),
                ])
                .arg("--nocapture")
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            for command in ["branch --set-upstream-to", "remote set-branches --add"] {
                assert!(
                    stderr.lines().any(|line| line.contains("warning:")
                        && line.contains(command)
                        && line.contains("could not lock config file")),
                    "{stderr}"
                );
            }
            return;
        }

        for single_branch in [false, true] {
            let (repo, origin) = publication_repo();
            let path = repo.path().to_str().unwrap();
            if single_branch {
                git(
                    repo.path(),
                    &[
                        "config",
                        "remote.origin.fetch",
                        "+refs/heads/main:refs/remotes/origin/main",
                    ],
                );
            }
            let lock = repo.path().join(".git/config.lock");
            std::fs::File::create_new(&lock).unwrap();
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let store =
                crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
            let mut options = super::super::tests::options();
            options.path = path.into();
            options.manual_finalization = true;
            options.head = Some("feature".into());
            options.verified_base_sha = Some(homeboy_test_support::git::output(
                path,
                &["rev-parse", "HEAD^"],
            ));
            options.verified_candidate_tree = Some(homeboy_test_support::git::output(
                path,
                &["rev-parse", "HEAD^{tree}"],
            ));
            options.changed_files = vec!["feature.txt".into()];
            let mut backend = super::super::tests::MockBackend::default();
            backend.real_git = true;
            backend.branch = "feature".into();

            let report = super::super::finalize_pr_with_backend(options, &mut backend, &store)
                .expect("the config lock must not stop publication");

            assert_eq!(report.status.as_str(), "review_ready");
            assert_eq!(backend.create_calls, 1);
            let tracking = report.publication_proof.git_tracking.unwrap();
            assert_eq!(
                tracking.verified_remote_sha,
                homeboy_test_support::git::output(
                    origin.path(),
                    &["rev-parse", "refs/heads/feature"]
                )
            );
            assert!(upstream(repo.path()).is_err());
        }
    }

    /// #19702: publication sets up its own branch from the candidate commit,
    /// so a worktree an operator left on a detached HEAD still publishes and
    /// stays where the operator left it.
    #[test]
    fn push_from_a_detached_worktree_sets_up_the_publication_branch() {
        let (repo, _origin) = publication_repo();
        let path = repo.path().to_str().unwrap().to_string();
        let commit_sha = homeboy_test_support::git::output(&path, &["rev-parse", "HEAD"]);
        git(repo.path(), &["checkout", "--detach", "main"]);
        let detached_at = homeboy_test_support::git::output(&path, &["rev-parse", "HEAD"]);

        let tracking = RealAgentTaskPrFinalizationBackend
            .push_branch(
                &mut publication_connection(&path, true).unwrap(),
                &path,
                &commit_sha,
                "fix/cook",
                None,
            )
            .expect("detached worktree publishes");

        assert_eq!(tracking.verified_remote_sha, commit_sha);
        assert_eq!(
            homeboy_test_support::git::output(&path, &["rev-parse", "refs/heads/fix/cook"]),
            commit_sha
        );
        assert_eq!(
            homeboy_test_support::git::output(&path, &["rev-parse", "fix/cook@{upstream}"]),
            commit_sha
        );
        assert_eq!(
            homeboy_test_support::git::output(&path, &["rev-parse", "HEAD"]),
            detached_at
        );
    }

    /// #20291: recovery publishes to an existing PR branch that an operator
    /// has checked out in another worktree of the same repository. The push
    /// lands on the remote branch and the operator's clean worktree
    /// fast-forwards with its index and files.
    #[test]
    fn push_to_a_branch_checked_out_in_another_worktree_publishes() {
        let (repo, _origin) = publication_repo();
        let path = repo.path().to_str().unwrap().to_string();
        git(repo.path(), &["push", "-u", "origin", "feature"]);
        let pr_head = homeboy_test_support::git::output(&path, &["rev-parse", "feature"]);
        std::fs::write(repo.path().join("recovered.txt"), "recovered").unwrap();
        git(repo.path(), &["add", "recovered.txt"]);
        git(repo.path(), &["commit", "-m", "recovered candidate"]);
        let commit_sha = homeboy_test_support::git::output(&path, &["rev-parse", "HEAD"]);
        git(repo.path(), &["reset", "--hard", &pr_head]);
        git(repo.path(), &["checkout", "--detach", "main"]);
        let operator = tempfile::tempdir().unwrap();
        let operator_path = operator.path().join("pr");
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                operator_path.to_str().unwrap(),
                "feature",
            ],
        );

        let live = RealAgentTaskPrFinalizationBackend
            .publication_head_sha(
                &publication_connection(&path, true).unwrap(),
                &path,
                "feature",
            )
            .unwrap();
        let tracking = RealAgentTaskPrFinalizationBackend
            .push_branch(
                &mut publication_connection(&path, true).unwrap(),
                &path,
                &commit_sha,
                "feature",
                live.as_deref(),
            )
            .expect("a branch checked out in another worktree still publishes");

        assert_eq!(tracking.verified_remote_sha, commit_sha);
        assert_eq!(
            homeboy_test_support::git::output(&path, &["rev-parse", "refs/remotes/origin/feature"]),
            commit_sha
        );
        assert_eq!(
            homeboy_test_support::git::output(&operator_path, &["status", "--porcelain"]),
            "",
            "the operator's worktree is left consistent"
        );
        assert_eq!(
            homeboy_test_support::git::output(&operator_path, &["rev-parse", "HEAD"]),
            commit_sha
        );
    }

    /// #20405: a PR branch cut from `main` with no commits of its own, then
    /// pushed to by someone else, is the target itself. Its gated base being
    /// on `main` does not make it this Cook's publication; only the recorded
    /// published commit does.
    #[test]
    fn foreign_push_to_a_pr_head_cut_from_main_targets_the_pr_head() {
        let (repo, origin) = publication_repo();
        let path = repo.path().to_str().unwrap();
        git(repo.path(), &["push", "origin", "main:feature"]);
        let verified = homeboy_test_support::git::output(path, &["rev-parse", "main"]);
        let other = tempfile::tempdir().unwrap();
        git(
            other.path(),
            &[
                "clone",
                "-b",
                "feature",
                origin.path().to_str().unwrap(),
                ".",
            ],
        );
        git(other.path(), &["config", "user.email", "test@example.com"]);
        git(other.path(), &["config", "user.name", "Test"]);
        std::fs::write(other.path().join("foreign.txt"), "x").unwrap();
        git(other.path(), &["add", "."]);
        git(other.path(), &["commit", "-m", "foreign"]);
        git(other.path(), &["push", "origin", "feature"]);
        let foreign = homeboy_test_support::git::output(origin.path(), &["rev-parse", "feature"]);

        let mut options = super::super::tests::options();
        options.path = path.to_string();
        options.manual_finalization = false;
        let candidate = crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: verified.clone(),
            candidate_sha: homeboy_test_support::git::output(path, &["rev-parse", "HEAD"]),
            tree_sha: homeboy_test_support::git::output(path, &["rev-parse", "HEAD^{tree}"]),
        };
        let observe = |options: &super::super::AgentTaskPrFinalizationOptions, open_pr| {
            super::super::target::observe_publication_target(
                &mut RealAgentTaskPrFinalizationBackend,
                &publication_connection(&options.path, false).unwrap(),
                options,
                "feature",
                &verified,
                &candidate,
                || open_pr,
            )
            .map(|observed| observed.target)
        };
        let target = observe(&options, true).unwrap();
        assert_eq!(
            target.kind,
            super::super::target::PublicationTargetKind::PrHead
        );
        assert_eq!(target.branch, "feature");
        assert_eq!(target.live_sha.as_deref(), Some(foreign.as_str()));
        assert_eq!(target.behind_by, Some(1));

        // The same head at the commit this Cook recorded publishing is its own.
        // Without an open PR an unowned head is no target: refuse it (#21251).
        let refusal = observe(&options, false).unwrap_err();
        assert!(
            refusal.message.contains("no record of pushing"),
            "{refusal:?}"
        );
        // Nor does an open PR make it one while a push of this Cook is unfinished.
        options.pushed = Some(super::super::PublicationPush {
            commit: "never-landed".into(),
            replaces: None,
            candidate_sha: String::new(),
            verified_base_sha: verified.clone(),
            target,
            base_move: None,
            changed_files: Vec::new(),
            reverified: None,
        });
        observe(&options, true).expect_err("the head moved under an unfinished push");
        options.pushed = None;
        options.published_head_sha = Some(foreign);
        let target = observe(&options, false).unwrap();
        assert_eq!(
            target.kind,
            super::super::target::PublicationTargetKind::BaseBranch
        );
        assert_eq!(target.live_sha, Some(verified));
    }

    #[test]
    fn failed_push_does_not_mutate_branch_tracking() {
        let (repo, origin) = publication_repo();
        let commit_sha = homeboy_test_support::git::output(repo.path(), &["rev-parse", "HEAD"]);
        // A rejecting pre-receive hook fails the push with non-transport
        // evidence, so the generic `git push failed` path is exercised.
        homeboy_test_support::write_executable(
            origin.path().join("hooks/pre-receive"),
            "#!/bin/sh\nexit 1\n",
            0o755,
        )
        .unwrap();

        let error = RealAgentTaskPrFinalizationBackend
            .push_branch(
                &mut publication_connection(repo.path().to_str().unwrap(), true).unwrap(),
                repo.path().to_str().unwrap(),
                &commit_sha,
                "feature",
                None,
            )
            .expect_err("push fails");

        assert!(error.message.contains("git push failed"));
        assert!(upstream(repo.path()).is_err());
    }

    /// #19786: a remote that accepts the push but leaves the branch unchanged
    /// fails with the typed blocker and leaves local tracking untouched.
    #[test]
    fn push_accepted_but_remote_branch_unchanged_is_a_typed_blocker() {
        let (repo, origin) = publication_repo();
        let path = repo.path().to_str().unwrap();
        let commit_sha = homeboy_test_support::git::output(path, &["rev-parse", "HEAD"]);
        homeboy_test_support::write_executable(
            origin.path().join("hooks/post-receive"),
            "#!/bin/sh\ngit update-ref -d refs/heads/feature\n",
            0o755,
        )
        .unwrap();

        let error = RealAgentTaskPrFinalizationBackend
            .push_branch(
                &mut publication_connection(path, true).unwrap(),
                path,
                &commit_sha,
                "feature",
                None,
            )
            .expect_err("unpublished commit must fail");

        assert_eq!(error.details["field"], "publication_not_on_remote");
        assert_eq!(error.details["blocker"]["expected_sha"], commit_sha);
        assert!(error.details["blocker"]["observed_sha"].is_null());
        assert!(upstream(repo.path()).is_err());
    }

    #[test]
    fn remote_head_read_honors_push_instead_of_over_the_fetch_url() {
        let _env = push_transport_env_lock();
        // The remote is addressed through an SSH-shaped fetch URL whose
        // transport is down; the operator routes pushes to a reachable local
        // destination with the same env-configured rewrite the host policy
        // would apply. The pre-publication remote-head read must follow the
        // effective push URL, not the fetch URL (#10734).
        let origin = tempfile::tempdir().unwrap();
        git(origin.path(), &["init", "--bare", "-b", "main"]);
        let repo = repo();
        git(
            repo.path(),
            &[
                "remote",
                "add",
                "origin",
                "git@git.example.test:acme/repo.git",
            ],
        );
        git(
            repo.path(),
            &["push", origin.path().to_str().unwrap(), "main"],
        );
        let path = repo.path().to_str().unwrap().to_string();
        let main_sha = homeboy_test_support::git::output(&path, &["rev-parse", "main"]);

        let fixture = tempfile::tempdir().unwrap();
        let ssh_fixture = fixture.path().join("unreachable-ssh");
        homeboy_test_support::write_executable(&ssh_fixture, "#!/bin/sh\nprintf '%s\\n' 'ssh: connect to host git.example.test port 22: Connection refused' >&2\nexit 255\n", 0o755)
        .unwrap();

        let _fixture_ssh = homeboy_core::test_support::EnvVarGuard::set(
            "GIT_SSH_COMMAND",
            ssh_fixture.to_str().unwrap(),
        );

        // While the fetch URL's transport is down, the read fails with the
        // same classified, retryable blocked action the push reports, with a
        // phase distinguishing the remote-head read from the push.
        let error =
            remote_branch_head(&publication_connection(&path, true).unwrap(), &path, "main")
                .expect_err("fetch URL transport is down");
        assert_eq!(error.retryable, Some(true));
        let preflight = &error.details["git_push_preflight"];
        assert_eq!(preflight["schema"], "homeboy/git-push-preflight/v1");
        assert_eq!(preflight["phase"], "remote_head_read");
        assert_eq!(preflight["classification"], "transport_unreachable");
        assert_eq!(preflight["remote"], "origin");
        assert_eq!(preflight["transport_kind"], "ssh");
        assert_eq!(preflight["host"], "git.example.test");
        assert_eq!(
            preflight["effective_push_url"],
            "git@git.example.test:acme/repo.git"
        );
        assert!(error
            .hints
            .iter()
            .any(|hint| hint.message.contains("Restore reachability")));

        // Operator recovery: the rewrite routes the read to the effective
        // push destination, which is reachable, without Git ever contacting
        // the dead fetch URL.
        drop(_fixture_ssh);
        // Repo-local, not process-global GIT_CONFIG_* env: a partially set
        // env layer would break every git command concurrent tests spawn.
        git(
            repo.path(),
            &[
                "config",
                &format!("url.{}.pushInsteadOf", origin.path().display()),
                "git@git.example.test:acme/repo.git",
            ],
        );

        assert_eq!(
            remote_branch_head(&publication_connection(&path, true).unwrap(), &path, "main")
                .expect("reads the effective push destination"),
            Some(main_sha)
        );
    }

    #[test]
    fn resolve_base_fetches_a_fresh_immutable_tracking_ref() {
        let repo = repo();
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);
        git(
            repo.path(),
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        git(repo.path(), &["push", "-u", "origin", "main"]);
        let clone = tempfile::tempdir().unwrap();
        homeboy_test_support::git::run(
            &std::env::current_dir().unwrap(),
            &[
                "clone",
                "-b",
                "main",
                remote.path().to_str().unwrap(),
                clone.path().to_str().unwrap(),
            ],
        );
        git(clone.path(), &["config", "user.email", "test@example.com"]);
        git(clone.path(), &["config", "user.name", "Test"]);
        std::fs::write(clone.path().join("remote.txt"), "fresh").unwrap();
        git(clone.path(), &["add", "remote.txt"]);
        git(clone.path(), &["commit", "-m", "remote advance"]);
        git(clone.path(), &["push", "origin", "main"]);
        let remote_head = homeboy_test_support::git::output(clone.path(), &["rev-parse", "HEAD"]);

        let resolved = RealAgentTaskPrFinalizationBackend
            .resolve_base(repo.path().to_str().unwrap(), "main")
            .expect("base fetched");

        assert_eq!(resolved.sha, remote_head.trim());
        assert_eq!(resolved.reference, "refs/homeboy/finalization/base/main");
    }

    #[test]
    fn resolve_verified_base_rematerializes_only_the_persisted_snapshot() {
        let repo = repo();
        let remote = tempfile::tempdir().unwrap();
        git(remote.path(), &["init", "--bare"]);
        git(
            repo.path(),
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        git(repo.path(), &["push", "-u", "origin", "main"]);
        git(repo.path(), &["checkout", "-b", "snapshot"]);
        std::fs::write(repo.path().join("snapshot.txt"), "snapshot").unwrap();
        git(repo.path(), &["add", "snapshot.txt"]);
        git(repo.path(), &["commit", "-m", "verified snapshot"]);
        let snapshot = homeboy_test_support::git::output(repo.path(), &["rev-parse", "HEAD"]);
        git(repo.path(), &["push", "origin", "snapshot"]);

        let clone = tempfile::tempdir().unwrap();
        homeboy_test_support::git::run(
            &std::env::current_dir().unwrap(),
            &[
                "clone",
                "--no-local",
                "--single-branch",
                "--branch",
                "main",
                remote.path().to_str().unwrap(),
                clone.path().to_str().unwrap(),
            ],
        );
        assert!(!homeboy_test_support::git::GitFixture::new(clone.path())
            .execute(&["cat-file", "-e", &format!("{snapshot}^{{commit}}")])
            .status
            .success());

        let resolved = RealAgentTaskPrFinalizationBackend
            .resolve_verified_base(clone.path().to_str().unwrap(), &snapshot)
            .expect("exact snapshot rematerialized");
        assert_eq!(resolved.sha, snapshot);
        assert!(homeboy_test_support::git::GitFixture::new(clone.path())
            .execute(&["cat-file", "-e", &format!("{}^{{commit}}", resolved.sha)])
            .status
            .success());

        for snapshot in ["not-a-sha", &"f".repeat(40)] {
            let error = RealAgentTaskPrFinalizationBackend
                .resolve_verified_base(clone.path().to_str().unwrap(), snapshot)
                .expect_err("malformed or unavailable snapshot is rejected");
            assert_eq!(
                error.code,
                homeboy_core::ErrorCode::ValidationInvalidArgument,
                "{snapshot}"
            );
        }
    }
}
