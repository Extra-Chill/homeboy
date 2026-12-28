use homeboy_core::git::run_git_trimmed;
use homeboy_core::git::run_git_trimmed_with_env;
use homeboy_engine_primitives::content_hash;
use std::path::{Path, PathBuf};

#[cfg(test)]
use super::attempt_workspace::prepare_attempt_workspace;
use super::*;
use crate::agent_task::AgentTaskCandidateCommit;

/// Ref namespace that pins harvested candidates against garbage collection.
pub(crate) const CANDIDATE_REF_PREFIX: &str = "refs/homeboy/candidates/";

/// Turn the attempt's final working tree (tracked + untracked, honoring
/// `.gitignore`) into one immutable candidate (#16303). Related rewritten
/// HEADs are retained as a second parent after the task's required parent.
///
/// The tree is built in a temporary index so the provider's index is never
/// written (#13448). The identity and message are the ones the request
/// carries (titled by the agent's review form as publication would be) and
/// the date is the parent's committer date, so the same tree on
/// the same parent is the same sha. A
/// tree equal to the base tree is `NoChanges`: no candidate is recorded.
#[cfg(test)]
fn harvest_candidate_commit(
    outcome: &mut AgentTaskOutcome,
    running: &RunningTask,
) -> Result<(), HarvestError> {
    harvest_candidate_commit_in_store(outcome, running, None)
}

pub(super) fn harvest_candidate_commit_in_store(
    outcome: &mut AgentTaskOutcome,
    running: &RunningTask,
    lifecycle_store: Option<&crate::agent_task_lifecycle::AgentTaskLifecycleStore>,
) -> Result<(), HarvestError> {
    let on_runner = crate::agent_task_lifecycle::execution_runner_id().is_some();
    let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::new();
    let result = timer.time("promote.harvest", || {
        harvest_candidate_commit_with_bundle(outcome, running, on_runner)
    });
    if let (
        Err(HarvestError::CandidateReplayConflict {
            onto,
            paths,
            candidate,
            ..
        }),
        Some(run_id),
        Some(lifecycle_store),
    ) = (&result, running.run_id.as_deref(), lifecycle_store)
    {
        // The conflict is the run's typed delivery blocker, the one recovery
        // reads, not only a diagnostic (#20391).
        if let Err(error) = crate::agent_task_service::record_base_conflict(
            lifecycle_store,
            run_id,
            replay_conflict_message(onto, paths, candidate),
            paths.clone(),
        ) {
            homeboy_core::log_status!(
                "harvest",
                "recording the base conflict blocker failed: {}",
                error
            );
        }
    }
    if let (Some(run_id), Some(lifecycle_store)) = (running.run_id.as_deref(), lifecycle_store) {
        let report = timer.into_report();
        let persist = (|| -> homeboy_core::Result<()> {
            let store = lifecycle_store.open_observation_initialized()?;
            store.record_phase_spans(
                run_id,
                &format!(
                    "harvest:{}:{}:{}",
                    running.task_id, running.attempt, report.spans[0].started_at
                ),
                &report,
            )
        })();
        if let Err(error) = persist {
            homeboy_core::log_status!("observe", "harvest timing persistence failed: {}", error);
        }
    }
    result
}

/// `bundle`: a Lab runner hands the candidate back as the commit itself.
fn harvest_candidate_commit_with_bundle(
    outcome: &mut AgentTaskOutcome,
    running: &RunningTask,
    bundle: bool,
) -> Result<(), HarvestError> {
    // Only Homeboy's harvest may assert a candidate or its continuation baseline.
    outcome.candidate = None;
    outcome.gate_feedback_baseline = None;
    if let Some(metadata) = outcome.metadata.as_object_mut() {
        metadata.remove("candidate_harvest_shape");
        metadata.remove("candidate_rebased_head_sha");
    }
    let Some(base) = running.task_base_sha.as_deref() else {
        return Ok(());
    };
    let Some(attempt_root) = running.request.workspace.root.as_deref().map(Path::new) else {
        return Ok(());
    };
    let run_id = running.run_id.as_deref().unwrap_or("unrecorded-run");
    let commit = running
        .request
        .workspace
        .candidate_commit
        .clone()
        .unwrap_or_default()
        .for_review_form(
            &outcome.outputs,
            crate::agent_task_review_dossier::PrTitlePolicy::from_declarations(
                &running.request.output_declarations,
            ),
        );
    let commit = Some(&commit);
    let feedback_candidate = crate::agent_task_candidate_tree::continues_from_recorded_candidate(
        &running.request.metadata,
        &running.request.inputs,
    )
    .then(|| {
        crate::agent_task_candidate_tree::cook_loop_candidate(&running.request).ok_or_else(|| {
            HarvestError::CandidateTreeMismatch {
                message: "gate feedback has no immutable candidate".into(),
            }
        })
    })
    .transpose()?;
    // A derived feedback checkout starts at the previous internal candidate,
    // but promotion still owns the original destination base. Flatten only
    // this continuation; ordinary harvest retains the provider's HEAD parent.
    let base = feedback_candidate
        .as_ref()
        .map(|c| c.base_sha.as_str())
        .unwrap_or(base);
    // The attempt's starting commit bounds which commits arrived during it.
    let start = running
        .request
        .workspace
        .attempt
        .as_ref()
        .map(|attempt| attempt.base_ref.as_str())
        .filter(|start| !start.trim().is_empty());
    let own_remote_ref = running.request.workspace.own_remote_ref.as_deref();
    let mut harvested_from_source = false;
    let mut replay_conflict = None;
    let root = if git_is_repository(attempt_root)? {
        outcome.candidate = keep_replay_conflict(
            candidate_from_workspace_with_parent(
                attempt_root,
                base,
                start,
                own_remote_ref,
                run_id,
                feedback_candidate.as_ref().map(|_| base),
                commit,
            ),
            &mut replay_conflict,
        )?;
        attempt_root
    } else if let Some(source_root) = reaped_attempt_source_root(running, attempt_root)? {
        // The attempt checkout was reaped (#15980). Its committed change set
        // survives in the durable source workspace, so harvest it from there.
        outcome.candidate = keep_replay_conflict(
            candidate_from_committed_head(source_root, base, start, own_remote_ref, run_id, commit),
            &mut replay_conflict,
        )?;
        harvested_from_source = outcome.candidate.is_some();
        source_root
    } else {
        return Ok(());
    };
    // Evidence is best effort once a replay conflict is held: no failure
    // writing it may drop the conflict that decides the outcome.
    let evidence = write_candidate_evidence(CandidateEvidence {
        outcome,
        running,
        root,
        attempt_root,
        base,
        start,
        run_id,
        feedback: feedback_candidate.as_ref(),
        harvested_from_source,
        replay_conflicted: replay_conflict.is_some(),
        bundle,
    });
    match (replay_conflict, evidence) {
        (Some(conflict), Err(error)) => {
            homeboy_core::log_status!(
                "harvest",
                "conflicted candidate evidence was not fully written: {:?}",
                error
            );
            Err(conflict)
        }
        (Some(conflict), Ok(())) => Err(conflict),
        (None, evidence) => evidence,
    }
}

/// What [`write_candidate_evidence`] records for one harvested candidate.
struct CandidateEvidence<'a> {
    outcome: &'a mut AgentTaskOutcome,
    running: &'a RunningTask,
    root: &'a Path,
    attempt_root: &'a Path,
    base: &'a str,
    start: Option<&'a str>,
    run_id: &'a str,
    feedback: Option<&'a crate::agent_task::AgentTaskCandidate>,
    harvested_from_source: bool,
    replay_conflicted: bool,
    bundle: bool,
}

/// The patch, metadata and (on a runner) bundle evidence of the harvested
/// candidate.
fn write_candidate_evidence(evidence: CandidateEvidence<'_>) -> Result<(), HarvestError> {
    let CandidateEvidence {
        outcome,
        running,
        root,
        attempt_root,
        base,
        start,
        run_id,
        feedback,
        harvested_from_source,
        replay_conflicted,
        bundle,
    } = evidence;
    let own_remote_ref = running.request.workspace.own_remote_ref.as_deref();
    let Some(candidate) = outcome.candidate.as_ref() else {
        if outcome.status == AgentTaskOutcomeStatus::Succeeded {
            crate::agent_task_provider::record_verified_unchanged_empty_attempt(outcome);
        }
        return Ok(());
    };
    // A provider no-op is measured against its starting HEAD, which can
    // already contain destination work. A harvested candidate supersedes that
    // attempt-local no-change proof: Cook must gate the full base..candidate.
    if let Some(metadata) = outcome.metadata.as_object_mut() {
        metadata.remove(crate::agent_task::HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY);
    }
    let candidate_sha = candidate.candidate_sha.clone();
    let candidate_base = candidate.base_sha.clone();
    // The commit is promotion authority, but callers still need durable,
    // inspectable patch evidence after the attempt checkout has been reaped.
    // Derive it from the immutable candidate, never a later worktree diff.
    let patch = homeboy_core::git::run_git_bytes_with_env(
        root,
        &[
            "diff",
            "--binary",
            "--full-index",
            &candidate_base,
            &candidate_sha,
        ],
        "read candidate patch",
        &[],
    )?;
    let patch_dir = candidate_bundle_path(running)?.with_extension("");
    std::fs::create_dir_all(&patch_dir).map_err(|error| HarvestError::ArtifactDirectory {
        path: patch_dir.clone(),
        message: error.to_string(),
    })?;
    let patch_path = patch_dir.join("changes.patch");
    std::fs::write(&patch_path, &patch).map_err(|error| HarvestError::ArtifactWrite {
        path: patch_path.clone(),
        message: error.to_string(),
    })?;
    outcome.artifacts.push(AgentTaskArtifact {
        id: format!("{}-attempt-{}-patch", running.task_id, running.attempt),
        kind: "patch".to_string(),
        name: Some("changes.patch".to_string()),
        path: Some(patch_path.display().to_string()),
        size_bytes: Some(patch.len() as u64),
        sha256: Some(patch_sha256(&patch)),
        metadata: serde_json::json!({ "candidate_sha": candidate_sha, "base_ref": candidate_base }),
        ..AgentTaskArtifact::default()
    });
    if !outcome.metadata.is_object() {
        outcome.metadata = serde_json::json!({});
    }
    if replay_conflicted {
        outcome.metadata["candidate_harvest_shape"] = serde_json::json!("upstream_replay_conflict");
    } else {
        let HarvestHead { head, shape } = harvest_head(root, base, start, own_remote_ref)?;
        match shape {
            HeadShape::Rebased => {
                outcome.metadata["candidate_harvest_shape"] =
                    serde_json::json!("rebased_head_merged");
                outcome.metadata["candidate_rebased_head_sha"] = serde_json::json!(head);
            }
            // The run metadata key set only shrinks (#19285): the shape and the
            // provider HEAD record the re-anchor without a new top-level key.
            HeadShape::UpstreamAdvanced { .. } => {
                outcome.metadata["candidate_harvest_shape"] =
                    serde_json::json!("upstream_reanchored");
                outcome.metadata["candidate_rebased_head_sha"] = serde_json::json!(head);
            }
            HeadShape::Descendant => {}
        }
    }
    outcome.metadata["source_provenance"] = serde_json::json!(running.source_provenance);
    outcome.gate_feedback_baseline = feedback.cloned();
    if harvested_from_source {
        outcome.metadata["candidate_harvest_root"] = serde_json::json!({
            "kind": "source_workspace",
            "reason": "attempt_workspace_unavailable",
            "attempt_root": attempt_root.display().to_string(),
            "source_root": root.display().to_string(),
        });
    }
    let candidate_ref = format!(
        "{CANDIDATE_REF_PREFIX}{}",
        homeboy_core::paths::sanitize_path_segment(run_id)
    );
    if bundle {
        // The bundle is the Lab handback of the candidate (#16303).
        let path = candidate_bundle_path(running)?;
        let path_arg = path.display().to_string();
        let exclude_base = format!("^{base}");
        let _bundling =
            crate::candidate_bundling::serialize_candidate_bundling().map_err(|error| {
                HarvestError::ArtifactWrite {
                    path: path.clone(),
                    message: error.message,
                }
            })?;
        run_git_trimmed(
            root,
            &homeboy_core::git::bounded_pack_args([
                "bundle",
                "create",
                &path_arg,
                &candidate_ref,
                &exclude_base,
            ]),
        )?;
        let bytes = std::fs::read(&path).map_err(|error| HarvestError::ArtifactWrite {
            path: path.clone(),
            message: error.to_string(),
        })?;
        outcome.artifacts.push(AgentTaskArtifact {
            id: format!(
                "{}-attempt-{}-candidate-bundle",
                running.task_id, running.attempt
            ),
            kind: crate::agent_task_promotion::CANDIDATE_BUNDLE_ARTIFACT_KIND.to_string(),
            path: Some(path_arg),
            size_bytes: Some(bytes.len() as u64),
            sha256: Some(patch_sha256(&bytes)),
            metadata: serde_json::json!({ "candidate_sha": candidate_sha, "base_ref": base }),
            ..AgentTaskArtifact::default()
        });
    }
    Ok(())
}

/// A replay conflict still harvests the agent's pinned commit as the
/// candidate; the conflict is held back until its evidence is written.
fn keep_replay_conflict(
    harvested: Result<Option<crate::agent_task::AgentTaskCandidate>, HarvestError>,
    conflict: &mut Option<HarvestError>,
) -> Result<Option<crate::agent_task::AgentTaskCandidate>, HarvestError> {
    if let Err(HarvestError::CandidateReplayConflict { candidate, .. }) = &harvested {
        let kept = (**candidate).clone();
        *conflict = harvested.err();
        return Ok(Some(kept));
    }
    harvested
}

/// The durable source workspace that stands in for a reaped attempt
/// checkout: only when it is a different path and still a Git repository.
fn reaped_attempt_source_root<'a>(
    running: &'a RunningTask,
    attempt_root: &Path,
) -> Result<Option<&'a Path>, HarvestError> {
    let Some(source_root) = running
        .source_workspace_root
        .as_deref()
        .map(Path::new)
        .filter(|source_root| *source_root != attempt_root)
    else {
        return Ok(None);
    };
    Ok(git_is_repository(source_root)?.then_some(source_root))
}

/// How the provider's HEAD relates to the pinned base.
enum HeadShape {
    /// HEAD descends from the base through the attempt's own commits.
    Descendant,
    /// HEAD rewrote history but still shares it with the base.
    Rebased,
    /// HEAD descends from the base through upstream commits the provider
    /// fetched or fast-forwarded onto (#19697): only the delta above
    /// `advance.tip` is the agent's, and it is replayed onto `start`.
    UpstreamAdvanced {
        start: String,
        advance: UpstreamAdvance,
    },
}

struct HarvestHead {
    head: String,
    shape: HeadShape,
}

/// Upstream commits a change picked up above the commit it started from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpstreamAdvance {
    /// The upstream commit the agent's own commits sit on.
    pub tip: String,
    /// The upstream commits between the start and `tip`, newest first.
    pub commits: Vec<String>,
}

/// The one owner of "which commits above `floor` are not the agent's"
/// (#19697). A commit reachable from a remote-tracking ref (`refs/remotes/*`)
/// is upstream: attempt checkouts cannot push, so anything a remote already
/// has was fetched, not authored. Commits only reachable from `head` are the
/// agent's. A Cook that publishes to, or continues, a remote branch names it as
/// `own_remote_ref` (`refs/remotes/<push_remote>/<head>`): commits already
/// there are its own, not upstream (#20406, #20678).
///
/// Returns `None` when `floor..head` holds no upstream commit, or when the
/// agent's commits are rooted on `floor` itself (the agent explicitly merged
/// upstream into its work, which the candidate keeps, #17346). Otherwise,
/// roots that are ancestors of another root are dropped. The remaining root
/// must be a single upstream tip so `tip..head` isolates the agent's change;
/// independent roots are refused. If there are no agent commits, `head` is
/// the tip. The returned commits are `floor..tip`, newest first.
pub(crate) fn upstream_advance(
    root: &Path,
    floor: &str,
    head: &str,
    own_remote_ref: Option<&str>,
) -> Result<Option<UpstreamAdvance>, HarvestError> {
    let range = [head.to_string(), format!("^{floor}")];
    let all = run_git_trimmed(root, &["rev-list", &range[0], &range[1]])?;
    // `--exclude` before `--remotes` matches names below `refs/remotes/`.
    let exclude = own_remote_ref.map(|own| {
        format!(
            "--exclude={}",
            own.strip_prefix("refs/remotes/").unwrap_or(own)
        )
    });
    let mut agent_args = vec!["rev-list", "--parents", &range[0], &range[1], "--not"];
    agent_args.extend(exclude.as_deref());
    agent_args.push("--remotes");
    let agent = run_git_trimmed(root, &agent_args)?;
    let agent: Vec<Vec<&str>> = agent
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    let agent_commits: std::collections::HashSet<&str> = agent
        .iter()
        .filter_map(|line| line.first().copied())
        .collect();
    let upstream: Vec<String> = all
        .lines()
        .filter(|sha| !agent_commits.contains(sha))
        .map(str::to_string)
        .collect();
    if upstream.is_empty() {
        return Ok(None);
    }
    let mut roots: Vec<&str> = Vec::new();
    for parent in agent.iter().flat_map(|line| line.iter().skip(1).copied()) {
        if !agent_commits.contains(parent) && !roots.contains(&parent) {
            roots.push(parent);
        }
    }
    let floor_sha = run_git_trimmed(root, &["rev-parse", &format!("{floor}^{{commit}}")])?;
    if roots.contains(&floor_sha.as_str()) {
        return Ok(None);
    }
    let independent;
    if roots.len() > 1 {
        let mut args = vec!["merge-base", "--independent"];
        args.extend_from_slice(&roots);
        independent = run_git_trimmed(root, &args)?;
        roots = independent.lines().collect();
    }
    let tip = match roots.as_slice() {
        [] => head.to_string(),
        [tip] if upstream.iter().any(|sha| sha == tip) => tip.to_string(),
        _ => {
            return Err(HarvestError::CandidateBaseAdvanced {
                base: floor.to_string(),
                head: head.to_string(),
                upstream_commits: upstream,
                reason: format!(
                    "the agent's commits do not sit on one upstream commit (roots: {})",
                    roots.join(", ")
                ),
            })
        }
    };
    let commits = run_git_trimmed(root, &["rev-list", &tip, &range[1]])?
        .lines()
        .map(str::to_string)
        .collect();
    Ok(Some(UpstreamAdvance { tip, commits }))
}

/// The tree of `onto` plus only the change `advance.tip..change` (#19697).
/// A delta that does not apply cleanly is refused, never approximated: the
/// refusal carries the agent's own commit on its real starting commit
/// `advance.tip`, so the work survives as a recoverable candidate (#20203).
pub(crate) fn replay_agent_delta(
    root: &Path,
    advance: &UpstreamAdvance,
    onto: &str,
    change: &str,
) -> Result<String, HarvestError> {
    let paths = match homeboy_core::git::replay_onto(root, Some(&advance.tip), onto, change)? {
        homeboy_core::git::Replay::Clean { tree } => return Ok(tree),
        homeboy_core::git::Replay::Conflict { paths } => paths,
    };
    let tree_sha = run_git_trimmed(root, &["rev-parse", &format!("{change}^{{tree}}")])?;
    Err(HarvestError::CandidateReplayConflict {
        onto: onto.to_string(),
        upstream_commits: advance.commits.clone(),
        paths,
        candidate: Box::new(crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: advance.tip.clone(),
            candidate_sha: change.to_string(),
            tree_sha,
        }),
    })
}

/// Pin the agent's own commit a replay conflict carries, so the refused
/// candidate stays immutable and recoverable (#20203).
fn pin_conflicted_candidate(root: &Path, run_id: &str, error: HarvestError) -> HarvestError {
    if let HarvestError::CandidateReplayConflict { candidate, .. } = &error {
        if let Err(pin) = pin_candidate_ref(root, run_id, &candidate.candidate_sha) {
            return pin;
        }
    }
    error
}

/// Accept rewritten history only when it still shares history with the base.
/// A descendant HEAD is checked for upstream commits above `start` (the
/// attempt's starting commit, else the base).
fn harvest_head(
    root: &Path,
    base: &str,
    start: Option<&str>,
    own_remote_ref: Option<&str>,
) -> Result<HarvestHead, HarvestError> {
    let head = run_git_trimmed(root, &["rev-parse", "HEAD^{commit}"])?;
    let rebased = !git_is_ancestor(root, base, &head)?;
    if !rebased {
        let start = match start {
            Some(start)
                if git_is_ancestor(root, base, start)? && git_is_ancestor(root, start, &head)? =>
            {
                run_git_trimmed(root, &["rev-parse", &format!("{start}^{{commit}}")])?
            }
            _ => base.to_string(),
        };
        let shape = match upstream_advance(root, &start, &head, own_remote_ref)? {
            Some(advance) => HeadShape::UpstreamAdvanced { start, advance },
            None => HeadShape::Descendant,
        };
        return Ok(HarvestHead { head, shape });
    }
    {
        let output = homeboy_core::git::run_git_output(
            root,
            &["merge-base", base, &head],
            "inspect harvest workspace",
        )
        .map_err(|error| HarvestError::Git {
            command: format!("git merge-base {base} {head}"),
            cwd: root.to_path_buf(),
            message: error.to_string(),
        })?;
        if output.status.code() == Some(1) {
            return Err(HarvestError::UnrelatedHead {
                base: base.to_string(),
                head,
            });
        }
        if !output.status.success() {
            return Err(HarvestError::Git {
                command: format!("git merge-base {base} {head}"),
                cwd: root.to_path_buf(),
                message: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
    }
    Ok(HarvestHead {
        head,
        shape: HeadShape::Rebased,
    })
}

fn pin_candidate_ref(root: &Path, run_id: &str, candidate_sha: &str) -> Result<(), HarvestError> {
    let candidate_ref = format!(
        "{CANDIDATE_REF_PREFIX}{}",
        homeboy_core::paths::sanitize_path_segment(run_id)
    );
    run_git_trimmed(root, &["update-ref", &candidate_ref, candidate_sha])?;
    Ok(())
}

/// Harvest only the committed change set of a workspace whose uncommitted
/// state Homeboy does not own (the source workspace standing in for a reaped
/// attempt checkout). Descendant HEADs are reused; rewritten HEADs are merged;
/// HEADs that picked up upstream commits are re-anchored on the start.
fn candidate_from_committed_head(
    root: &Path,
    base: &str,
    start: Option<&str>,
    own_remote_ref: Option<&str>,
    run_id: &str,
    commit: Option<&AgentTaskCandidateCommit>,
) -> Result<Option<crate::agent_task::AgentTaskCandidate>, HarvestError> {
    let HarvestHead { head, shape } = harvest_head(root, base, start, own_remote_ref)?;
    let tree = match &shape {
        HeadShape::UpstreamAdvanced { start, advance } => {
            replay_agent_delta(root, advance, start, &head)
                .map_err(|error| pin_conflicted_candidate(root, run_id, error))?
        }
        _ => run_git_trimmed(root, &["rev-parse", &format!("{head}^{{tree}}")])?,
    };
    let tree = without_generated_changes(root, base, &tree)?;
    if tree == run_git_trimmed(root, &["rev-parse", &format!("{base}^{{tree}}")])? {
        return Ok(None);
    }
    let candidate_sha = match shape {
        HeadShape::Rebased => write_candidate_commit(
            root,
            &tree,
            &[base.to_string(), head.clone()],
            &head,
            commit,
        )?,
        HeadShape::UpstreamAdvanced { start, .. } => {
            if tree == run_git_trimmed(root, &["rev-parse", &format!("{start}^{{tree}}")])? {
                start
            } else {
                write_candidate_commit(root, &tree, &[start], &head, commit)?
            }
        }
        HeadShape::Descendant => {
            if tree == run_git_trimmed(root, &["rev-parse", &format!("{head}^{{tree}}")])? {
                head
            } else {
                write_candidate_commit(root, &tree, std::slice::from_ref(&head), &head, commit)?
            }
        }
    };
    pin_candidate_ref(root, run_id, &candidate_sha)?;
    Ok(Some(crate::agent_task::AgentTaskCandidate {
        excluded_dependency_paths: 0,
        base_sha: base.to_string(),
        candidate_sha,
        tree_sha: tree,
    }))
}

/// Capture one owned worktree without touching its live index.
pub(crate) fn candidate_from_workspace(
    root: &Path,
    base: &str,
    run_id: &str,
    commit: Option<&AgentTaskCandidateCommit>,
) -> Result<Option<crate::agent_task::AgentTaskCandidate>, HarvestError> {
    candidate_from_workspace_with_parent(root, base, None, None, run_id, None, commit)
}

fn candidate_from_workspace_with_parent(
    root: &Path,
    base: &str,
    start: Option<&str>,
    own_remote_ref: Option<&str>,
    run_id: &str,
    parent: Option<&str>,
    commit: Option<&AgentTaskCandidateCommit>,
) -> Result<Option<crate::agent_task::AgentTaskCandidate>, HarvestError> {
    if !git_is_repository(root)? {
        return Ok(None);
    }
    let HarvestHead { head, shape } = harvest_head(root, base, start, own_remote_ref)?;
    let merged_parents = |parent: &str, head: &str| {
        homeboy_core::git::merged_parents(root, parent, head).map_err(|error| HarvestError::Git {
            command: format!("list merges in {parent}..{head}"),
            cwd: root.to_path_buf(),
            message: error.to_string(),
        })
    };
    // A flattened continuation keeps what the agent merged (trunk, an
    // upstream) as later parents, so the merge survives into promotion and
    // publication instead of conflicting again (#17346).
    let mut parents = vec![parent
        .unwrap_or(match &shape {
            HeadShape::Rebased => base,
            HeadShape::UpstreamAdvanced { start, .. } => start,
            HeadShape::Descendant => &head,
        })
        .to_string()];
    match (&shape, parent) {
        // Preserve both fast-forward ancestry from the destination and the
        // provider's rewritten history, including its newer upstream base.
        (HeadShape::Rebased, _) => parents.push(head.clone()),
        // Upstream commits the provider fetched are never candidate parents.
        (HeadShape::UpstreamAdvanced { start, .. }, Some(parent)) => {
            parents.extend(merged_parents(parent, start)?)
        }
        (HeadShape::Descendant, Some(parent)) => parents.extend(merged_parents(parent, &head)?),
        _ => {}
    }
    // A merge the provider staged but did not commit (`git merge --no-commit`,
    // or a resolved conflict) is still a merge: keep its merged-in parents
    // instead of flattening the target's content onto HEAD (#16527).
    let pending = homeboy_core::git::pending_merge(root).map_err(|error| HarvestError::Git {
        command: "read MERGE_HEAD".to_string(),
        cwd: root.to_path_buf(),
        message: error.to_string(),
    })?;
    for merged in &pending {
        if !parents.contains(merged) && !git_is_ancestor(root, merged, &parents[0])? {
            parents.push(merged.clone());
        }
    }
    let index = homeboy_core::git::private_index(root).map_err(|error| HarvestError::Git {
        command: "create candidate harvest Git index".to_string(),
        cwd: root.to_path_buf(),
        message: error.to_string(),
    })?;
    let index_path = index.path().display().to_string();
    let index_env = &[("GIT_INDEX_FILE".into(), index_path)];
    run_git_trimmed_with_env(root, &["read-tree", "HEAD"], index_env)?;
    run_git_trimmed_with_env(root, &["add", "--all", "--", "."], index_env)?;
    let worktree_tree = run_git_trimmed_with_env(root, &["write-tree"], index_env)?;
    let (worktree_tree, excluded_dependency_paths) =
        match crate::agent_task_dependency_paths::DependencyPaths::load(root)? {
            Some(manifest) => manifest.filter(root, &worktree_tree)?,
            None => (worktree_tree, 0),
        };
    // A clean committed destination is already an immutable candidate; do not
    // manufacture an empty child commit merely because the provider was a no-op.
    if excluded_dependency_paths == 0
        && parent.is_none()
        && pending.is_empty()
        && worktree_tree == run_git_trimmed(root, &["rev-parse", "HEAD^{tree}"])?
    {
        return candidate_from_committed_head(root, base, start, own_remote_ref, run_id, commit);
    }
    let tree = match &shape {
        HeadShape::UpstreamAdvanced { start, advance } => {
            // The worktree becomes the agent's commit on its real starting
            // commit, built like any candidate: a replay conflict keeps it as
            // the recoverable candidate (#20391).
            let worktree_tree = without_generated_changes(root, &advance.tip, &worktree_tree)?;
            let worktree = write_candidate_commit(
                root,
                &worktree_tree,
                std::slice::from_ref(&head),
                &head,
                commit,
            )?;
            replay_agent_delta(root, advance, start, &worktree)
                .map_err(|error| pin_conflicted_candidate(root, run_id, error))?
        }
        _ => worktree_tree,
    };
    let tree = without_generated_changes(root, base, &tree)?;
    if tree == run_git_trimmed(root, &["rev-parse", &format!("{base}^{{tree}}")])? {
        return Ok(None);
    }
    let candidate_sha = write_candidate_commit(root, &tree, &parents, &head, commit)?;
    pin_candidate_ref(root, run_id, &candidate_sha)?;
    Ok(Some(crate::agent_task::AgentTaskCandidate {
        excluded_dependency_paths,
        base_sha: base.to_string(),
        candidate_sha,
        tree_sha: tree,
    }))
}

fn without_generated_changes(root: &Path, base: &str, tree: &str) -> Result<String, HarvestError> {
    crate::agent_task_generated_paths::candidate_without_generated_changes(root, base, tree)
        .map_err(|error| HarvestError::Git {
            command: "keep generated candidate paths at base".to_string(),
            cwd: root.to_path_buf(),
            message: error.to_string(),
        })
}

/// The commit is authored under the identity and task-derived message the
/// request carries; a request without one keeps Homeboy's fallback identity.
fn write_candidate_commit(
    root: &Path,
    tree: &str,
    parents: &[String],
    head: &str,
    commit: Option<&AgentTaskCandidateCommit>,
) -> Result<String, HarvestError> {
    let fallback;
    let commit = match commit {
        Some(commit) => commit,
        None => {
            fallback = AgentTaskCandidateCommit::default();
            &fallback
        }
    };
    let date = format!(
        "@{} +0000",
        run_git_trimmed(root, &["log", "-1", "--format=%ct", head])?
    );
    let mut identity_env = commit.identity_env().to_vec();
    identity_env.extend([
        ("GIT_AUTHOR_DATE", date.as_str()),
        ("GIT_COMMITTER_DATE", date.as_str()),
    ]);
    let mut commit_args = vec!["-c", "commit.gpgSign=false", "commit-tree", tree];
    for parent in parents {
        commit_args.extend(["-p", parent.as_str()]);
    }
    commit_args.extend(["-m", commit.message.as_str()]);
    run_git_trimmed_with_env(
        root,
        &commit_args,
        &identity_env
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect::<Vec<_>>(),
    )
    .map_err(HarvestError::from)
}

/// A deadline can interrupt an otherwise valid workspace diff before the
/// provider has completed its result contract. Keep that distinction on the
/// durable artifact: it is recoverable evidence, never an implicitly complete
/// provider result.
pub(super) fn mark_timeout_workspace_candidates_incomplete(outcome: &mut AgentTaskOutcome) {
    if outcome.candidate.is_none() {
        return;
    }
    if !outcome.metadata.is_object() {
        outcome.metadata = serde_json::json!({});
    }
    outcome.metadata["timeout_recovery"] = serde_json::json!({
        "incomplete": true,
        "recoverable_candidate_count": 1,
    });
}

fn patch_sha256(contents: impl AsRef<[u8]>) -> String {
    content_hash::sha256_hex(contents.as_ref())
}

fn candidate_bundle_path(running: &RunningTask) -> Result<PathBuf, HarvestError> {
    let run_id = running.run_id.as_deref().unwrap_or("unrecorded-run");
    let root = super::artifact_root_for_running(running)?;
    let dir = root
        .join("agent-task")
        .join("candidate-bundles")
        .join(homeboy_core::paths::sanitize_path_segment(run_id))
        .join(homeboy_core::paths::sanitize_path_segment(&running.task_id));
    std::fs::create_dir_all(&dir).map_err(|error| HarvestError::ArtifactDirectory {
        path: dir.clone(),
        message: error.to_string(),
    })?;
    Ok(dir.join(format!(
        "attempt-{}-{}.bundle",
        running.attempt, running.artifact_nonce
    )))
}

fn git_is_ancestor(cwd: &Path, base: &str, head: &str) -> Result<bool, HarvestError> {
    let output = homeboy_core::git::run_git_output(
        cwd,
        &["merge-base", "--is-ancestor", base, head],
        "inspect harvest workspace",
    )
    .map_err(|error| HarvestError::Git {
        command: format!("git merge-base --is-ancestor {base} {head}"),
        cwd: cwd.to_path_buf(),
        message: error.to_string(),
    })?;
    Ok(output.status.success())
}

pub(super) fn git_is_repository(cwd: &Path) -> Result<bool, HarvestError> {
    let output = match homeboy_core::git::run_git_output(
        cwd,
        &["rev-parse", "--is-inside-work-tree"],
        "inspect harvest workspace",
    ) {
        Ok(output) => output,
        Err(error) => {
            // A missing or inaccessible cwd (e.g. reaped scratch workspace)
            // is not a git repository. Return false so callers can fall back
            // instead of propagating ENOENT as a hard harvest failure.
            if !cwd.exists() {
                return Ok(false);
            }
            return Err(HarvestError::Git {
                command: "git rev-parse --is-inside-work-tree".to_string(),
                cwd: cwd.to_path_buf(),
                message: error.to_string(),
            });
        }
    };
    Ok(output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "true")
}

/// Report workspace changes while excluding state injected by Homeboy's runner.
pub(super) fn git_status_porcelain(cwd: &Path) -> Result<String, HarvestError> {
    git_status_ignoring_snapshot_excludes(cwd, &[])
}

/// Same cleanliness surface as [`git_status_porcelain`], plus
/// declared snapshot excludes so omitted tracked context is not source dirt.
pub(super) fn git_status_ignoring_snapshot_excludes(
    cwd: &Path,
    sync_excludes: &[String],
) -> Result<String, HarvestError> {
    let extra = homeboy_core::source_snapshot::git_exclude_pathspecs(sync_excludes);
    let mut args = vec![
        "status".to_string(),
        "--porcelain=v1".to_string(),
        "--untracked-files=all".to_string(),
        "--".to_string(),
        ".".to_string(),
    ];
    args.extend(extra);
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    run_git_trimmed(cwd, &args).map_err(HarvestError::from)
}

// Preserve the scheduler's diagnostic schema at its core Git boundary.
impl From<homeboy_core::Error> for HarvestError {
    fn from(error: homeboy_core::Error) -> Self {
        let field = |key| error.details[key].as_str().unwrap_or_default();
        let message = ["io_error", "stderr", "stdout"]
            .into_iter()
            .map(field)
            .find(|text| !text.is_empty())
            .unwrap_or(&error.message);
        Self::Git {
            command: field("command").to_owned(),
            cwd: PathBuf::from(field("cwd")),
            message: message.to_owned(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum HarvestError {
    DirtyWorkspace {
        status: String,
    },
    UnrelatedHead {
        base: String,
        head: String,
    },
    /// HEAD carries upstream commits whose surrounding agent delta could not
    /// be isolated from them (#19697).
    CandidateBaseAdvanced {
        base: String,
        head: String,
        upstream_commits: Vec<String>,
        reason: String,
    },
    /// The agent's own delta conflicts with the pinned base `onto` at `paths`.
    /// `candidate` is the agent's commit on its real starting commit, the
    /// immutable candidate a rework starts from (#20203).
    CandidateReplayConflict {
        onto: String,
        upstream_commits: Vec<String>,
        paths: Vec<String>,
        candidate: Box<crate::agent_task::AgentTaskCandidate>,
    },
    Git {
        command: String,
        cwd: PathBuf,
        message: String,
    },
    ArtifactDirectory {
        path: PathBuf,
        message: String,
    },
    ArtifactWrite {
        path: PathBuf,
        message: String,
    },
    Adoption {
        message: String,
    },
    CandidateTreeMismatch {
        message: String,
    },
    CandidateBaselineUnavailable {
        message: String,
        run_id: String,
    },
    SnapshotInvalidated {
        message: String,
    },
    WorkspaceBaseUnavailable {
        base: String,
        cwd: PathBuf,
        message: String,
    },
}

pub(super) fn committed_harvest_preflight_outcome(task_id: String) -> AgentTaskOutcome {
    AgentTaskOutcome {
        schema: crate::agent_task::AGENT_TASK_OUTCOME_SCHEMA.to_string(),
        task_id,
        status: AgentTaskOutcomeStatus::Failed,
        summary: None,
        failure_classification: None,
        artifacts: Vec::new(),
        typed_artifacts: Vec::new(),
        evidence_refs: vec![crate::agent_task::AgentTaskEvidenceRef {
            kind: "scheduler".to_string(),
            uri: "homeboy://agent-task/committed-harvest-preflight".to_string(),
            label: Some("committed-change harvest preflight".to_string()),
        }],
        diagnostics: Vec::new(),
        outputs: serde_json::Value::Null,
        workflow: None,
        follow_up: None,
        metadata: serde_json::Value::Null,
        candidate: None,
        provider_readiness_routing: None,
        provider_readiness_exhaustion: None,
        gate_feedback_baseline: None,
    }
}

pub(super) fn committed_harvest_failure(
    mut outcome: AgentTaskOutcome,
    error: HarvestError,
) -> AgentTaskOutcome {
    if let HarvestError::CandidateBaselineUnavailable { message, run_id } = &error {
        let next_action = format!("Restore the persisted candidate ref or bundle in the retry workspace, then run `homeboy agent-task recover {run_id}`");
        outcome.status = AgentTaskOutcomeStatus::CandidateRecoverable;
        outcome.failure_classification = None;
        outcome.summary = Some(format!(
            "Gate-feedback candidate baseline is unavailable: {message}. {next_action}"
        ));
        outcome.diagnostics.push(AgentTaskDiagnostic {
            class: "agent_task.gate_feedback_candidate_baseline_unavailable".to_string(),
            message: message.clone(),
            data: serde_json::json!({"recoverable": true, "next_action": next_action, "source_run_id": run_id}),
        });
        return outcome;
    }
    if let HarvestError::CandidateReplayConflict {
        onto,
        upstream_commits,
        paths,
        candidate,
    } = error
    {
        return replay_conflict_outcome(outcome, onto, upstream_commits, paths, *candidate);
    }
    // Harvest is secondary evidence collection. If execution already failed and
    // there is no candidate to harvest, a Git/provenance inspection failure
    // must not replace the provider's actionable failure reason. Workspace
    // cleanliness and candidate-baseline violations remain fail-closed below.
    let preserve_execution_failure = outcome.status != AgentTaskOutcomeStatus::Succeeded
        && outcome.candidate.is_none()
        && matches!(error, HarvestError::Git { .. });
    let (class, message, data) = match error {
        HarvestError::DirtyWorkspace { status } => (
            "agent_task.committed_harvest_dirty_workspace",
            "refusing committed-change harvest from a workspace with pre-existing uncommitted changes"
                .to_string(),
            serde_json::json!({ "status": status }),
        ),
        HarvestError::UnrelatedHead { base, head } => (
            "agent_task.committed_harvest_unrelated_head",
            "workspace HEAD shares no history with the task base; refusing to harvest unrelated commits"
                .to_string(),
            serde_json::json!({ "base": base, "head": head }),
        ),
        HarvestError::CandidateBaseAdvanced {
            base,
            head,
            upstream_commits,
            reason,
        } => (
            "agent_task.candidate_base_advanced",
            format!(
                "workspace HEAD {head} carries {} upstream commit(s) above the Cook base {base} that are not the agent's ({}); refusing to publish them as candidate work: {reason}",
                upstream_commits.len(),
                upstream_commits.join(", ")
            ),
            serde_json::json!({ "base": base, "head": head, "upstream_commits": upstream_commits, "reason": reason }),
        ),
        HarvestError::Git {
            command,
            cwd,
            message,
        } => (
            "agent_task.committed_harvest_git_failed",
            format!("committed-change harvest failed while running {command}: {message}"),
            serde_json::json!({ "command": command, "cwd": cwd.display().to_string(), "stderr": message }),
        ),
        HarvestError::ArtifactDirectory { path, message } => (
            "agent_task.committed_harvest_artifact_failed",
            format!("committed-change harvest could not create artifact directory {}: {message}", path.display()),
            serde_json::json!({ "path": path, "operation": "create_dir_all", "error": message }),
        ),
        HarvestError::ArtifactWrite { path, message } => (
            "agent_task.committed_harvest_artifact_failed",
            format!("committed-change harvest could not write patch artifact {}: {message}", path.display()),
            serde_json::json!({ "path": path, "operation": "write", "error": message }),
        ),
        HarvestError::Adoption { message } => (
            "agent_task.attempt_workspace_adoption_failed",
            format!("could not materialize explicitly adopted candidate: {message}"),
            serde_json::json!({ "error": message }),
        ),
        HarvestError::CandidateTreeMismatch { message } => (
            "agent_task.gate_feedback_candidate_baseline_mismatch",
            format!("refusing gate-feedback retry candidate baseline: {message}"),
            serde_json::json!({ "error": message }),
        ),
        HarvestError::CandidateBaselineUnavailable { .. }
        | HarvestError::CandidateReplayConflict { .. } => unreachable!("handled above"),
        HarvestError::WorkspaceBaseUnavailable { base, cwd, message } => (
            "agent_task.workspace_base_unavailable",
            format!("Cook workspace base {base} is unavailable: {message}. The provider did not run and no work was produced; retry with a new attempt."),
            serde_json::json!({ "base": base, "cwd": cwd, "error": message, "pre_provider": true }),
        ),
        HarvestError::SnapshotInvalidated { message } => (
            "agent_task.workspace_snapshot_invalidated",
            format!("Cook workspace snapshot was invalidated before provider execution: {message}"),
            serde_json::json!({ "error": message, "pre_provider": true }),
        ),
    };
    if preserve_execution_failure {
        outcome.diagnostics.push(AgentTaskDiagnostic {
            class: class.to_string(),
            message,
            data,
        });
        return outcome;
    }
    outcome.status = AgentTaskOutcomeStatus::Failed;
    outcome.failure_classification = Some(AgentTaskFailureClassification::ExecutionFailed);
    outcome.summary = Some(message.clone());
    outcome.diagnostics.push(AgentTaskDiagnostic {
        class: class.to_string(),
        message,
        data,
    });
    outcome
}

/// The one description of a replay conflict, shared by the outcome and the
/// recorded `base_conflict` delivery blocker.
fn replay_conflict_message(
    onto: &str,
    paths: &[String],
    candidate: &crate::agent_task::AgentTaskCandidate,
) -> String {
    format!(
        "the agent's change {}..{} conflicts with the Cook base {onto} at {}; the candidate is kept on {} for rework",
        candidate.base_sha,
        candidate.candidate_sha,
        paths.join(", "),
        candidate.base_sha
    )
}

/// The agent's work conflicts with the pinned base: it stays a recoverable
/// candidate, pinned on its real starting commit, with a `base_conflict`
/// delivery blocker naming the conflict instead of a discarded failure
/// (#20203).
fn replay_conflict_outcome(
    mut outcome: AgentTaskOutcome,
    onto: String,
    upstream_commits: Vec<String>,
    paths: Vec<String>,
    candidate: crate::agent_task::AgentTaskCandidate,
) -> AgentTaskOutcome {
    let message = replay_conflict_message(&onto, &paths, &candidate);
    outcome.status = AgentTaskOutcomeStatus::CandidateRecoverable;
    outcome.failure_classification = None;
    outcome.summary = Some(message.clone());
    outcome.diagnostics.push(AgentTaskDiagnostic {
        class: "agent_task.candidate_replay_conflict".to_string(),
        message,
        data: serde_json::json!({
            "recoverable": true,
            "delivery_blocker": crate::agent_task_service::CookDeliveryBlockerCode::BaseConflict.as_str(),
            "base": onto,
            "upstream_tip": candidate.base_sha,
            "candidate": candidate.candidate_sha,
            "paths": paths,
            "upstream_commits": upstream_commits,
        }),
    });
    outcome.candidate = Some(candidate);
    outcome
}

#[cfg(test)]
mod committed_harvest_tests {
    use super::*;
    use crate::agent_task::{
        AgentTaskExecutor, AgentTaskLimits, AgentTaskPolicy, AgentTaskWorkspace,
        AGENT_TASK_REQUEST_SCHEMA,
    };
    use homeboy_core::cook_status::GateVerdict;

    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    static LAB_ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    #[test]
    fn unavailable_provider_remains_primary_when_hash_check_fails_without_candidate() {
        let mut outcome = committed_harvest_preflight_outcome("task-1".to_string());
        outcome.status = AgentTaskOutcomeStatus::Failed;
        outcome.failure_classification = Some(AgentTaskFailureClassification::ExecutionFailed);
        outcome.summary = Some("provider unavailable: account_unavailable".to_string());
        outcome.diagnostics.push(AgentTaskDiagnostic {
            class: "agent_task.provider_unavailable".to_string(),
            message: "selected provider account is unavailable".to_string(),
            data: serde_json::json!({"reason": "account_unavailable"}),
        });

        let failed = committed_harvest_failure(
            outcome,
            HarvestError::Git {
                command: "verify workspace content hash".to_string(),
                cwd: PathBuf::from("/lab/workspace"),
                message: "workspace content hash mismatch (expected abc, got def)".to_string(),
            },
        );

        assert_eq!(failed.status, AgentTaskOutcomeStatus::Failed);
        assert_eq!(
            failed.summary.as_deref(),
            Some("provider unavailable: account_unavailable")
        );
        assert!(failed.diagnostics.iter().any(|diagnostic| {
            diagnostic.class == "agent_task.provider_unavailable"
                && diagnostic.data["reason"] == "account_unavailable"
        }));
        assert!(failed.diagnostics.iter().any(|diagnostic| {
            diagnostic.class == "agent_task.committed_harvest_git_failed"
                && diagnostic.message.contains("content hash mismatch")
        }));
        assert!(failed.outcome_candidate().is_none());
    }

    #[test]
    fn changed_workspace_remains_fail_closed_during_harvest() {
        let mut outcome = committed_harvest_preflight_outcome("task-1".to_string());
        outcome.status = AgentTaskOutcomeStatus::Failed;
        outcome.summary = Some("provider unavailable: account_unavailable".to_string());

        let failed = committed_harvest_failure(
            outcome,
            HarvestError::DirtyWorkspace {
                status: " M src/lib.rs".to_string(),
            },
        );

        assert_eq!(failed.status, AgentTaskOutcomeStatus::Failed);
        assert!(failed
            .summary
            .as_deref()
            .is_some_and(|summary| summary.contains("refusing committed-change harvest")));
        assert!(failed.diagnostics.iter().any(|diagnostic| {
            diagnostic.class == "agent_task.committed_harvest_dirty_workspace"
                && diagnostic.data["status"] == " M src/lib.rs"
        }));
    }

    #[test]
    fn process_context_rejects_incomplete_lab_transport_before_scheduler_execution() {
        let _guard = LAB_ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("Lab environment lock");
        std::env::set_var(
            homeboy_core::observation::SOURCE_SNAPSHOT_METADATA_ENV,
            r#"{"runner_id":"lab"}"#,
        );
        std::env::remove_var(homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV);

        let error = HarvestExecutionContext::from_current_process()
            .expect_err("a lone source snapshot must be rejected");

        assert!(error
            .to_string()
            .contains("incomplete Lab snapshot transport"));
        std::env::remove_var(homeboy_core::observation::SOURCE_SNAPSHOT_METADATA_ENV);
    }

    use homeboy_test_support::git::output as git;

    fn gate_feedback_request(workspace: &Path, current_diff: String) -> AgentTaskRequest {
        AgentTaskRequest {
            schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: "source-gate-fix-2".to_string(),
            group_key: None,
            parent_plan_id: Some("source-run".to_string()),
            executor: AgentTaskExecutor {
                backend: "test".to_string(),
                selector: None,
                runtime_selection: None,
                required_capabilities: Vec::new(),
                secret_env: Vec::new(),
                model: None,
                config: serde_json::Value::Null,
            },
            instructions:
                "Continue the Homeboy cook loop from the current candidate worktree state."
                    .to_string(),
            inputs: serde_json::json!({ "cook_loop": {
                "source_run_id": "source-run",
                "source_task_id": "source",
                "source_patch_task_id": "source",
                "failed_gates": [{ "gate_id": "visible" }],
                "next_attempt": 2,
                "to_worktree": workspace.display().to_string(),
                "current_diff": current_diff,
            }}),
            source_refs: Vec::new(),
            workspace: AgentTaskWorkspace {
                root: Some(workspace.display().to_string()),
                ..Default::default()
            },
            component_contracts: Vec::new(),
            policy: AgentTaskPolicy::default(),
            limits: AgentTaskLimits::default(),
            expected_artifacts: Vec::new(),
            artifact_declarations: Vec::new(),
            output_declarations: Vec::new(),
            runtime_tools: Vec::new(),
            metadata: serde_json::json!({ "cook_loop": { "kind": "deterministic-gate-feedback" }}),
            provider_readiness_routing: None,
            cook_baseline: None,
        }
    }

    fn candidate_patch(workspace: &Path) -> String {
        git(workspace, &["add", "--all"]);
        let patch = homeboy_core::git::run_git(
            workspace,
            &["diff", "--cached", "--binary", "--full-index", "HEAD"],
            "read fixture patch",
        )
        .expect("candidate patch");
        git(workspace, &["reset", "--quiet"]);
        patch
    }

    #[test]
    fn attempt_workspace_skip_dependencies_also_skips_promotion_installs() {
        homeboy_core::test_support::with_isolated_home(|_| {
            use crate::agent_task_promotion::{promote, AgentTaskPromotionRequest};
            let temp = tempfile::tempdir().unwrap();
            let (workspace, _) = candidate_attempt_repo(temp.path());
            std::fs::write(
                workspace.join("homeboy.json"),
                r#"{
                "id":"fixture", "deps":{"provider":"fixture", "commands":{
                    "install":{"argv":["sh","-c","touch install-ran; exit 1"]}
                }}
            }"#,
            )
            .unwrap();
            git(&workspace, &["add", "homeboy.json"]);
            git(&workspace, &["commit", "-m", "dependency contract"]);
            let base = git(&workspace, &["rev-parse", "HEAD"]);
            let mut request = gate_feedback_request(&workspace, String::new());
            request.metadata["cook_hydrate_dependencies"] = serde_json::json!(false);
            let scratch = tempfile::tempdir().unwrap();
            let attempt =
                prepare_attempt_workspace(&mut request, Some(&base), None, scratch.path())
                    .unwrap()
                    .unwrap();
            assert_eq!(
                request.metadata["cook_attempt_workspace_setup"]["outcomes"],
                serde_json::json!([])
            );
            assert!(!attempt.root().join("install-ran").exists());
            let running =
                committed_harvest_running_task(temp.path(), &workspace, None, base.clone());
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            outcome.status = AgentTaskOutcomeStatus::Succeeded;
            std::fs::write(workspace.join("file.txt"), "candidate\n").unwrap();
            git(&workspace, &["commit", "-am", "candidate"]);
            harvest_candidate_commit_with_bundle(&mut outcome, &running, true).unwrap();
            git(&workspace, &["reset", "--hard", &base]);
            let plan = AgentTaskPlan::new("skip-plan", vec![running.request.clone()]);
            let run = crate::agent_task_lifecycle::submit_plan(&plan, Some("skip-run")).unwrap();
            let promotion = promote(AgentTaskPromotionRequest {
                source: serde_json::to_string(&outcome).unwrap(),
                source_run_id: Some(run.run_id),
                source_path: None,
                source_worktree_path: Some(workspace.clone()),
                base_ref: None,
                task_base_sha: Some(base),
                candidate_ref: None,
                to_worktree: workspace.display().to_string(),
                task_id: None,
                artifact_id: None,
                dry_run: false,
                gates: crate::agent_task_gate::VerifyGateOptions {
                    verify: vec!["test ! -e install-ran".into()],
                    hydrate_dependencies: false,
                    ..Default::default()
                },
                provider_invocation: None,
                repository_integrity_evidence: None,
            })
            .unwrap();
            assert!(promotion.finalization_eligible(), "{promotion:?}");
            assert!(!workspace.join("install-ran").exists());
        });
    }

    #[test]
    fn harvest_excludes_hydration_but_keeps_provider_edits_in_the_same_subtree() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            let (workspace, _) = candidate_attempt_repo(temp.path());
            std::fs::write(workspace.join("homeboy.json"), serde_json::json!({
                "id": "fixture", "deps": {"provider": "fixture", "commands": {"install": {"argv": ["sh", "-c",
                    "printf lock > sodium_compat/composer.lock; printf changed > sodium_compat/vendor/tracked.php; touch sodium_compat/vendor/setup.php sodium_compat/vendor/edited.php"]}}}
            }).to_string()).unwrap();
            std::fs::create_dir_all(workspace.join("sodium_compat/vendor")).unwrap();
            std::fs::write(
                workspace.join("sodium_compat/vendor/tracked.php"),
                "original",
            )
            .unwrap();
            git(&workspace, &["add", "."]);
            git(&workspace, &["commit", "-m", "dependency fixture"]);
            let base = git(&workspace, &["rev-parse", "HEAD"]);
            let mut request = gate_feedback_request(&workspace, String::new());
            let scratch = tempfile::tempdir().unwrap();
            let attempt =
                prepare_attempt_workspace(&mut request, Some(&base), None, scratch.path())
                    .unwrap()
                    .unwrap();
            let root = attempt.root();
            assert!(root.join("sodium_compat/vendor/setup.php").is_file());
            std::fs::write(
                root.join("sodium_compat/vendor/edited.php"),
                "provider edit",
            )
            .unwrap();
            std::fs::write(root.join("file.txt"), "provider edit").unwrap();
            git(root, &["add", "--all"]);
            git(root, &["commit", "-m", "provider committed all files"]);
            let candidate = candidate_from_workspace(root, &base, "dependency-fixture", None)
                .unwrap()
                .unwrap();
            assert_eq!(candidate.excluded_dependency_paths, 3);
            assert_eq!(
                git(
                    root,
                    &["diff", "--name-only", &base, &candidate.candidate_sha]
                ),
                "file.txt\nsodium_compat/vendor/edited.php"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("sodium_compat/vendor/tracked.php")).unwrap(),
                "changed"
            );
        });
    }

    /// #15355: the provider's detached checkout must have its submodules
    /// before the provider starts, or a submodule/workspace repository can
    /// neither install nor build there.
    #[test]
    fn attempt_workspace_initializes_submodules_before_the_provider_starts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let library = temp.path().join("library");
        std::fs::create_dir(&library).expect("library");
        git(&library, &["init", "--quiet", "-b", "main"]);
        git(&library, &["config", "user.email", "test@example.com"]);
        git(&library, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(library.join("lib.txt"), "library\n").expect("library file");
        git(&library, &["add", "lib.txt"]);
        git(&library, &["commit", "--quiet", "-m", "library"]);

        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        git(&workspace, &["init", "--quiet", "-b", "main"]);
        git(&workspace, &["config", "user.email", "test@example.com"]);
        git(&workspace, &["config", "user.name", "Homeboy Test"]);
        git(
            &workspace,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                &library.display().to_string(),
                "vendor/library",
            ],
        );
        // Only the source checkout can satisfy the submodule.
        git(
            &workspace,
            &[
                "config",
                "--file",
                ".gitmodules",
                "submodule.vendor/library.url",
                "https://example.invalid/library.git",
            ],
        );
        git(&workspace, &["submodule", "sync", "--quiet"]);
        git(&workspace, &["add", "--all"]);
        git(&workspace, &["commit", "--quiet", "-m", "superproject"]);
        let head = git(&workspace, &["rev-parse", "HEAD"]);

        let mut request = gate_feedback_request(&workspace, String::new());
        let scratch = tempfile::tempdir().expect("attempt scratch");
        prepare_attempt_workspace(&mut request, Some(&head), None, scratch.path())
            .expect("attempt workspace")
            .expect("isolated attempt");

        let attempt_root = PathBuf::from(request.workspace.root.as_deref().expect("attempt root"));
        assert_ne!(attempt_root, workspace);
        assert_eq!(
            std::fs::read_to_string(attempt_root.join("vendor/library/lib.txt"))
                .expect("submodule initialized in the attempt checkout"),
            "library\n"
        );
        let setup = &request.metadata["cook_attempt_workspace_setup"];
        assert_eq!(setup["schema"], "homeboy/cook-attempt-workspace-setup/v1");
        let submodules = setup["outcomes"]
            .as_array()
            .expect("setup outcomes")
            .iter()
            .find(|outcome| outcome["provider_id"] == "git-submodules")
            .expect("submodule setup evidence");
        assert_eq!(submodules["status"], "succeeded", "{setup}");
        assert_eq!(submodules["workspace"], "cook_attempt_workspace");
        // An initialized submodule at its pinned commit is not a change.
        assert_eq!(
            git(&attempt_root, &["status", "--porcelain"]),
            "",
            "setup must not dirty the attempt checkout"
        );
    }

    #[test]
    fn gate_feedback_baseline_allows_only_the_recorded_candidate_and_harvests_remediation_delta() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        git(&workspace, &["init", "--quiet", "-b", "main"]);
        git(&workspace, &["config", "user.email", "test@example.com"]);
        git(&workspace, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(workspace.join("candidate.txt"), "base\n").expect("base");
        git(&workspace, &["add", "candidate.txt"]);
        git(&workspace, &["commit", "--quiet", "-m", "base"]);
        std::fs::write(workspace.join("candidate.txt"), "candidate\n").expect("candidate");
        std::fs::write(workspace.join("new-candidate.txt"), "new candidate\n")
            .expect("new candidate");
        let current_diff = candidate_patch(&workspace);
        let mut request = gate_feedback_request(&workspace, current_diff);
        let base = git(&workspace, &["rev-parse", "HEAD"]);
        git(&workspace, &["add", "-A"]);
        let tree = git(&workspace, &["write-tree"]);
        let candidate = git(
            &workspace,
            &["commit-tree", &tree, "-p", &base, "-m", "candidate"],
        );
        git(&workspace, &["reset", "--mixed", &base]);
        request.inputs["cook_loop"]["candidate_commit"] =
            serde_json::json!({"base_sha":base,"candidate_sha":candidate,"tree_sha":tree});

        let preflight =
            prepare_committed_harvest(&request, None, &HarvestExecutionContext::default())
                .expect("recorded promoted candidate is accepted");
        let source_base = preflight.base_sha.expect("source base");
        let scratch = tempfile::tempdir().expect("attempt scratch");
        let attempt = prepare_attempt_workspace(
            &mut request,
            Some(&source_base),
            preflight.candidate_baseline.as_ref(),
            scratch.path(),
        )
        .expect("attempt workspace")
        .expect("isolated attempt");
        let attempt_root = PathBuf::from(request.workspace.root.as_deref().expect("attempt root"));
        assert_eq!(
            std::fs::read_to_string(attempt_root.join("candidate.txt"))
                .expect("candidate baseline"),
            "candidate\n"
        );
        assert_eq!(
            std::fs::read_to_string(attempt_root.join("new-candidate.txt"))
                .expect("new candidate baseline"),
            "new candidate\n"
        );
        std::fs::write(attempt_root.join("remediation.txt"), "green\n").expect("remediation");
        git(&attempt_root, &["add", "remediation.txt"]);
        git(&attempt_root, &["commit", "--quiet", "-m", "remediation"]);
        let remediation_base = attempt.base_sha().to_string();
        let patch = homeboy_core::git::run_git(
            &attempt_root,
            &["diff", "--binary", &remediation_base, "HEAD"],
            "read fixture patch",
        )
        .expect("remediation delta");
        assert!(patch.contains("remediation.txt"));
        assert!(!patch.contains("new-candidate.txt"));
        assert!(
            !patch.contains("-base"),
            "candidate is not replayed in remediation"
        );
    }

    #[test]
    fn gate_feedback_retry_resolves_materialized_candidate_in_fresh_repository() {
        let temp = tempfile::tempdir().unwrap();
        let (controller, base) = candidate_attempt_repo(temp.path());
        let fresh = temp.path().join("fresh");
        git(
            temp.path(),
            &[
                "clone",
                "--quiet",
                controller.to_str().unwrap(),
                fresh.to_str().unwrap(),
            ],
        );
        std::fs::write(controller.join("candidate.txt"), "candidate\n").unwrap();
        git(&controller, &["add", "candidate.txt"]);
        git(&controller, &["commit", "-m", "failed candidate"]);
        let sha = git(&controller, &["rev-parse", "HEAD"]);
        let tree = git(&controller, &["rev-parse", "HEAD^{tree}"]);
        git(
            &controller,
            &["update-ref", "refs/homeboy/candidates/cook-1", &sha],
        );
        git(&controller, &["reset", "--hard", &base]);
        assert!(run_git_trimmed(&fresh, &["cat-file", "-e", &sha])
            .map_err(HarvestError::from)
            .is_err());
        let mut request = gate_feedback_request(&fresh, String::new());
        request.inputs["cook_loop"]["candidate_commit"] = serde_json::json!({
            "base_sha": base, "candidate_sha": sha, "tree_sha": tree
        });
        request.inputs["cook_loop"]["source_run_id"] = serde_json::json!("cook-1");
        // Source materialization imports the candidate before the scheduler runs.
        git(
            &fresh,
            &[
                "fetch",
                "--no-tags",
                controller.to_str().unwrap(),
                "refs/homeboy/candidates/cook-1",
            ],
        );
        let preflight =
            prepare_committed_harvest(&request, None, &HarvestExecutionContext::default()).unwrap();
        assert_eq!(
            preflight.candidate_baseline.as_ref().unwrap().candidate_sha,
            sha
        );
        assert_eq!(git(&fresh, &["rev-parse", "HEAD"]), base);
        let scratch = tempfile::tempdir().unwrap();
        let attempt = prepare_attempt_workspace(
            &mut request,
            preflight.base_sha.as_deref(),
            preflight.candidate_baseline.as_ref(),
            scratch.path(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(attempt.base_sha(), sha);
        assert_eq!(
            std::fs::read_to_string(attempt.root().join("candidate.txt")).unwrap(),
            "candidate\n"
        );
    }

    #[test]
    fn gate_feedback_retry_missing_baseline_is_recoverable() {
        let temp = tempfile::tempdir().unwrap();
        let (workspace, base) = candidate_attempt_repo(temp.path());
        let mut request = gate_feedback_request(&workspace, String::new());
        request.inputs["cook_loop"]["candidate_commit"] = serde_json::json!({
            "base_sha": base, "candidate_sha": "a".repeat(40), "tree_sha": "b".repeat(40)
        });
        let error = prepare_committed_harvest(&request, None, &HarvestExecutionContext::default())
            .unwrap_err();
        let outcome = committed_harvest_failure(
            committed_harvest_preflight_outcome(request.task_id.clone()),
            error,
        );
        assert_eq!(outcome.status, AgentTaskOutcomeStatus::CandidateRecoverable);
        assert_eq!(outcome.failure_classification, None);
        assert_eq!(outcome.diagnostics[0].data["recoverable"], true);
        assert!(outcome.diagnostics[0].data["next_action"]
            .as_str()
            .unwrap()
            .contains("homeboy agent-task recover"));
    }

    #[test]
    fn gate_feedback_baseline_clean_source_preserves_candidate_and_harvests_remediation() {
        for (derived, advanced) in [(false, false), (false, true), (true, false)] {
            let temp = tempfile::tempdir().unwrap();
            let (workspace, base) = candidate_attempt_repo(temp.path());
            std::fs::write(workspace.join("candidate.txt"), "candidate\n").unwrap();
            git(&workspace, &["add", "candidate.txt"]);
            git(&workspace, &["commit", "-m", "failed candidate"]);
            let candidate = git(&workspace, &["rev-parse", "HEAD"]);
            let tree = git(&workspace, &["rev-parse", "HEAD^{tree}"]);
            let diff = git(&workspace, &["diff", &base, &candidate]);
            if !derived {
                git(&workspace, &["reset", "--hard", &base]);
            }
            if advanced {
                std::fs::write(workspace.join("upstream.txt"), "upstream only\n").unwrap();
                git(&workspace, &["add", "upstream.txt"]);
                git(&workspace, &["commit", "-m", "advance main"]);
            }
            let source_head = git(&workspace, &["rev-parse", "HEAD"]);
            assert!(git(&workspace, &["status", "--porcelain"]).is_empty());
            let mut request = gate_feedback_request(&workspace, diff);
            request.inputs["cook_loop"]["candidate_commit"] =
                serde_json::json!({"base_sha":base,"candidate_sha":candidate,"tree_sha":tree});
            let capability = derived.then(|| {
                crate::agent_task_service::test_derived_cook_baseline_capability(
                    workspace.clone(),
                    candidate.clone(),
                    tree.clone(),
                    &request.task_id,
                    None,
                )
            });
            let preflight = prepare_committed_harvest(
                &request,
                capability.as_ref(),
                &HarvestExecutionContext::default(),
            )
            .unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let attempt = prepare_attempt_workspace(
                &mut request,
                preflight.base_sha.as_deref(),
                preflight.candidate_baseline.as_ref(),
                scratch.path(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(attempt.base_sha(), candidate);
            assert_eq!(
                std::fs::read_to_string(attempt.root().join("candidate.txt")).unwrap(),
                "candidate\n"
            );
            std::fs::write(attempt.root().join("remediation.txt"), "fixed\n").unwrap();
            git(attempt.root(), &["add", "remediation.txt"]);
            git(attempt.root(), &["commit", "-m", "remediation"]);
            let mut running = committed_harvest_running_task(
                temp.path(),
                attempt.root(),
                None,
                attempt.base_sha().to_string(),
            );
            running.request = request;
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            harvest_candidate_commit_with_bundle(&mut outcome, &running, false).unwrap();
            let harvested = outcome.candidate.as_ref().unwrap();
            assert_eq!(harvested.base_sha, base);
            assert_eq!(
                git(
                    attempt.root(),
                    &["rev-parse", &format!("{}^", harvested.candidate_sha)]
                ),
                base
            );
            assert_eq!(
                git(
                    attempt.root(),
                    &["diff", "--name-only", &base, &harvested.candidate_sha]
                ),
                "candidate.txt\nremediation.txt"
            );
            assert_candidate_patch(&outcome, attempt.root());
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), source_head);
            assert!(git(&workspace, &["status", "--porcelain"]).is_empty());
        }
    }

    #[test]
    fn gate_feedback_lab_derived_baseline_resumes_staged_candidate() {
        // Snapshot authentication is a runner responsibility; exercise the real
        // scheduler preflight and controller evidence writer with real Git.
        use homeboy_core::lab_workspace_provenance::*;
        use homeboy_core::source_snapshot::SourceSnapshot;
        struct VerifiedTransport;
        impl LabWorkspaceProvenanceProvider for VerifiedTransport {
            fn verify_lab_workspace(
                &self,
                _: &str,
                _: &Path,
                _: SourceSnapshot,
                _: serde_json::Value,
                require_git_root: bool,
            ) -> Result<LabWorkspaceProvenanceInfo, String> {
                assert!(require_git_root);
                Ok(LabWorkspaceProvenanceInfo::default())
            }
            fn materialize_verified_lab_snapshot_git_baseline(
                &self,
                _: &str,
                _: &Path,
                _: SourceSnapshot,
                _: serde_json::Value,
            ) -> Result<String, String> {
                panic!("already a Git checkout")
            }
            fn verify_lab_workspace_from_env(
                &self,
                _: &str,
                _: &Path,
            ) -> Result<LabWorkspaceProvenanceInfo, String> {
                panic!("explicit transport")
            }
        }
        homeboy_core::test_support::with_isolated_home(|_| {
            let temp = tempfile::tempdir().unwrap();
            let (workspace, base) = candidate_attempt_repo(temp.path());
            std::fs::write(workspace.join("candidate.txt"), "candidate\n").unwrap();
            git(&workspace, &["add", "."]);
            git(&workspace, &["commit", "-m", "failed candidate"]);
            let candidate = git(&workspace, &["rev-parse", "HEAD"]);
            let tree = git(&workspace, &["rev-parse", "HEAD^{tree}"]);
            let diff = git(&workspace, &["diff", &base, &candidate]);
            git(&workspace, &["reset", "--soft", &base]);
            let mut request = gate_feedback_request(&workspace, diff);
            request.inputs["cook_loop"]["candidate_commit"] = serde_json::json!({
                "base_sha": base, "candidate_sha": candidate, "tree_sha": tree,
            });
            let plan = AgentTaskPlan::new("gate-retry", vec![request.clone()]);
            let baseline = crate::agent_task_service::materialize_initial_candidate_baseline(
                &plan,
                Some(&workspace),
                "failed-run",
            )
            .unwrap()
            .unwrap();
            let evidence = baseline.capability().verified_baseline_provenance();
            assert_eq!(git(&baseline.path, &["rev-parse", "HEAD^"]), base);
            assert_eq!(git(&baseline.path, &["rev-parse", "HEAD^{tree}"]), tree);
            assert_ne!(evidence.baseline_commit, candidate);
            request.workspace.root = Some(baseline.path.display().to_string());
            // Only serialized evidence crosses the Lab boundary, not capability.
            register_lab_workspace_provenance_provider(Box::new(VerifiedTransport));
            let context = HarvestExecutionContext::from_lab_transport(
                SourceSnapshot::default(),
                serde_json::json!({"source_provenance": {"verified_cook_baseline": evidence}}),
            )
            .unwrap();
            let preflight = prepare_committed_harvest(&request, None, &context).unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let attempt = prepare_attempt_workspace(
                &mut request,
                preflight.base_sha.as_deref(),
                preflight.candidate_baseline.as_ref(),
                scratch.path(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(git(attempt.root(), &["rev-parse", "HEAD^{tree}"]), tree);
            assert_eq!(
                std::fs::read_to_string(attempt.root().join("candidate.txt")).unwrap(),
                "candidate\n"
            );
        });
    }

    #[test]
    fn gate_feedback_baseline_adopts_current_dirty_tree_after_pr_advances() {
        let temp = tempfile::tempdir().unwrap();
        let (workspace, _) = candidate_attempt_repo(temp.path());
        std::fs::write(workspace.join("file.txt"), "candidate\n").unwrap();
        let mut request = gate_feedback_request(&workspace, candidate_patch(&workspace));
        request.inputs["cook_loop"]["candidate_commit"] = serde_json::to_value(
            crate::agent_task_candidate_tree::current_workspace_candidate(&workspace).unwrap(),
        )
        .unwrap();
        git(&workspace, &["add", "."]);
        git(&workspace, &["commit", "-m", "publish candidate"]);
        std::fs::write(workspace.join("unrelated.txt"), "maintainer\n").unwrap();
        git(&workspace, &["add", "."]);
        git(&workspace, &["commit", "-m", "advance PR"]);
        let head = git(&workspace, &["rev-parse", "HEAD"]);
        std::fs::write(workspace.join("adopted.txt"), "adopted\n").unwrap();
        let preflight =
            prepare_committed_harvest(&request, None, &HarvestExecutionContext::default()).unwrap();
        let admitted = preflight.candidate_baseline.as_ref().unwrap();
        assert_eq!(admitted.base_sha, head);
        assert_eq!(
            admitted.tree_sha,
            crate::agent_task_candidate_tree::workspace_tree(&workspace).unwrap()
        );
        assert!(preflight.source_provenance.unwrap()["baseline_admission"].is_object());
        let scratch = tempfile::tempdir().unwrap();
        prepare_attempt_workspace(
            &mut request,
            preflight.base_sha.as_deref(),
            Some(admitted),
            scratch.path(),
        )
        .unwrap();
        let root = Path::new(request.workspace.root.as_deref().unwrap());
        assert!(root.join("unrelated.txt").exists());
        assert!(root.join("adopted.txt").exists());
    }

    #[test]
    fn gate_feedback_baseline_rejects_mismatched_or_extra_dirty_changes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        git(&workspace, &["init", "--quiet", "-b", "main"]);
        git(&workspace, &["config", "user.email", "test@example.com"]);
        git(&workspace, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(workspace.join("file.txt"), "base\n").expect("base");
        git(&workspace, &["add", "file.txt"]);
        git(&workspace, &["commit", "--quiet", "-m", "base"]);
        std::fs::write(workspace.join("file.txt"), "candidate\n").expect("candidate");
        let recorded = candidate_patch(&workspace);
        std::fs::write(workspace.join("extra.txt"), "unrelated\n").expect("extra");
        let error = prepare_committed_harvest(
            &gate_feedback_request(&workspace, recorded.clone()),
            None,
            &HarvestExecutionContext::default(),
        )
        .expect_err("untracked unrelated dirt must fail closed");
        assert!(matches!(error, HarvestError::CandidateTreeMismatch { .. }));

        std::fs::remove_file(workspace.join("extra.txt")).expect("remove extra");
        let error = prepare_committed_harvest(
            &gate_feedback_request(&workspace, "not a patch".to_string()),
            None,
            &HarvestExecutionContext::default(),
        )
        .expect_err("mismatched recorded diff must fail closed");
        assert!(matches!(error, HarvestError::CandidateTreeMismatch { .. }));

        let mut ordinary = gate_feedback_request(&workspace, String::new());
        ordinary.metadata = serde_json::Value::Null;
        let error = prepare_committed_harvest(&ordinary, None, &HarvestExecutionContext::default())
            .expect_err("ordinary dirty worktree remains refused");
        assert!(matches!(error, HarvestError::DirtyWorkspace { .. }));
    }

    fn assert_candidate_patch(outcome: &AgentTaskOutcome, repository: &Path) {
        let candidate = outcome.candidate.as_ref().expect("candidate");
        assert_eq!(outcome.artifacts.len(), 1, "patch only, no local bundle");
        let patch = &outcome.artifacts[0];
        assert_eq!(patch.kind, "patch");
        assert_eq!(patch.name.as_deref(), Some("changes.patch"));
        let bytes =
            std::fs::read(patch.path.as_ref().expect("patch path")).expect("retained bytes");
        let expected = homeboy_core::git::run_git(
            repository,
            &[
                "diff",
                "--binary",
                "--full-index",
                &candidate.base_sha,
                &candidate.candidate_sha,
            ],
            "read fixture patch",
        )
        .expect("candidate diff");
        assert!(!bytes.is_empty());
        assert_eq!(bytes, expected.as_bytes());
        assert_eq!(patch.size_bytes, Some(bytes.len() as u64));
        assert_eq!(patch.sha256.as_deref(), Some(patch_sha256(&bytes).as_str()));
        assert_eq!(patch.metadata["candidate_sha"], candidate.candidate_sha);
    }

    #[test]
    fn uncommitted_harvest_ignores_the_linked_index_lock_and_preserves_commits() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&source).expect("source");
        git(&source, &["init", "-b", "main"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        git(&source, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(source.join("file.txt"), "base\n").expect("base file");
        git(&source, &["add", "-A"]);
        git(&source, &["commit", "-m", "base"]);
        git(
            &source,
            &[
                "worktree",
                "add",
                "--detach",
                workspace.to_str().expect("UTF-8 worktree path"),
                "HEAD",
            ],
        );
        let base = git(&workspace, &["rev-parse", "HEAD"]);

        // The provider commits one edit, then makes another uncommitted edit.
        std::fs::write(workspace.join("file.txt"), "provider change\n").expect("provider edit");
        git(&workspace, &["add", "file.txt"]);
        git(&workspace, &["commit", "-m", "provider commit"]);
        std::fs::write(workspace.join("late.txt"), "late provider change\n")
            .expect("late provider edit");
        let index_lock =
            PathBuf::from(git(&workspace, &["rev-parse", "--absolute-git-dir"])).join("index.lock");
        std::fs::write(&index_lock, b"held by provider").expect("hold linked-worktree index lock");

        let request = AgentTaskRequest {
            schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: "task-1".to_string(),
            group_key: None,
            parent_plan_id: None,
            executor: AgentTaskExecutor {
                backend: "test".to_string(),
                selector: None,
                runtime_selection: None,
                required_capabilities: Vec::new(),
                secret_env: Vec::new(),
                model: None,
                config: serde_json::Value::Null,
            },
            instructions: String::new(),
            inputs: serde_json::Value::Null,
            source_refs: Vec::new(),
            workspace: AgentTaskWorkspace {
                root: Some(workspace.display().to_string()),
                ..Default::default()
            },
            component_contracts: Vec::new(),
            policy: AgentTaskPolicy::default(),
            limits: AgentTaskLimits::default(),
            expected_artifacts: Vec::new(),
            artifact_declarations: Vec::new(),
            output_declarations: Vec::new(),
            runtime_tools: Vec::new(),
            metadata: serde_json::Value::Null,
            provider_readiness_routing: None,
            cook_baseline: None,
        };
        let running = RunningTask {
            task_id: "task-1".to_string(),
            request,
            workspace_key: None,
            executor_key: "test".to_string(),
            model_key: None,
            resource_units: 1,
            exclusive_resource_keys: Vec::new(),
            attempt: 1,
            started_at: Instant::now(),
            timeout_ms: None,
            execution_deadline_unix_ms: None,
            timeout_cancel_requested: false,
            cancellation: Default::default(),
            rotation_index: 0,
            rotation_transitions_used: 0,
            rotation_attempts: Vec::new(),
            readiness_skips: Vec::new(),
            provider_capacity_key: "test-capacity".to_string(),
            candidate_artifacts: Vec::new(),
            retry_attempts: Vec::new(),
            source_workspace_root: None,
            _attempt_workspace: None,
            run_id: Some("metadata-exclude-test".to_string()),
            artifact_root: None,
            artifact_nonce: "test-artifact".to_string(),
            task_base_sha: Some(base.clone()),
            source_provenance: None,
            scratch: crate::controller_scratch::ControllerScratchAllocation {
                path: temp.path().join("controller-scratch"),
                lease_id: "test-lease-1".to_string(),
                index_path: temp.path().join("resources.json"),
            },
            adoption: None,
            join_handle: None,
        };
        std::fs::create_dir_all(&running.scratch.path).expect("scratch dir");

        let mut outcome = committed_harvest_preflight_outcome("task-1".to_string());
        outcome.status = AgentTaskOutcomeStatus::Succeeded;
        harvest_candidate_commit(&mut outcome, &running).expect("harvest candidate");
        assert!(index_lock.exists());
        assert_eq!(git(&workspace, &["diff", "--cached", "--name-only"]), "");
        assert_candidate_patch(&outcome, &workspace);
        let candidate = outcome.candidate.unwrap();
        let diff = git(
            &workspace,
            &["diff", &candidate.base_sha, &candidate.candidate_sha],
        );
        assert!(diff.contains("+provider change"));
        assert!(diff.contains("+late provider change"));
    }

    /// A controller-local cell binds no Lab transport, so ambient Lab metadata
    /// from another run changes nothing about its harvest preflight.
    #[test]
    fn local_harvest_preflight_ignores_ambient_lab_metadata() {
        let _guard = LAB_ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("Lab environment lock");
        std::env::remove_var(homeboy_core::observation::SOURCE_SNAPSHOT_METADATA_ENV);
        std::env::set_var(
            homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV,
            serde_json::json!({
                "runner_id": "other-lab",
                "remote_workspace": "/runner/workspace",
                "sync_mode": "snapshot"
            })
            .to_string(),
        );
        let temp = tempfile::tempdir().expect("tempdir");
        let directory = temp.path().join("directory");
        std::fs::create_dir(&directory).expect("plain directory");
        let (repository, head) = candidate_attempt_repo(temp.path());

        for (case, workspace, base) in [
            ("plain directory", directory, None),
            ("Git repository", repository, Some(head)),
        ] {
            let mut request = gate_feedback_request(&workspace, String::new());
            request.inputs = serde_json::Value::Null;
            request.metadata = serde_json::Value::Null;
            let preflight =
                prepare_committed_harvest(&request, None, &HarvestExecutionContext::default())
                    .expect(case);
            assert_eq!(preflight.base_sha, base, "{case}");
            assert!(preflight.source_provenance.is_none(), "{case}");
        }
        std::env::remove_var(homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV);
    }

    fn committed_harvest_running_task(
        temp: &Path,
        attempt_root: &Path,
        source_root: Option<&Path>,
        base: String,
    ) -> RunningTask {
        let request = AgentTaskRequest {
            schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: "reaped-task".to_string(),
            group_key: None,
            parent_plan_id: None,
            executor: AgentTaskExecutor {
                backend: "test".to_string(),
                selector: None,
                runtime_selection: None,
                required_capabilities: Vec::new(),
                secret_env: Vec::new(),
                model: None,
                config: serde_json::Value::Null,
            },
            instructions: String::new(),
            inputs: serde_json::Value::Null,
            source_refs: Vec::new(),
            workspace: AgentTaskWorkspace {
                root: Some(attempt_root.display().to_string()),
                ..Default::default()
            },
            component_contracts: Vec::new(),
            policy: AgentTaskPolicy::default(),
            limits: AgentTaskLimits::default(),
            expected_artifacts: Vec::new(),
            artifact_declarations: Vec::new(),
            output_declarations: Vec::new(),
            runtime_tools: Vec::new(),
            metadata: serde_json::Value::Null,
            provider_readiness_routing: None,
            cook_baseline: None,
        };
        let running = RunningTask {
            task_id: "reaped-task".to_string(),
            request,
            workspace_key: None,
            executor_key: "test".to_string(),
            model_key: None,
            resource_units: 1,
            exclusive_resource_keys: Vec::new(),
            attempt: 3,
            started_at: Instant::now(),
            timeout_ms: None,
            execution_deadline_unix_ms: None,
            timeout_cancel_requested: false,
            cancellation: Default::default(),
            rotation_index: 0,
            rotation_transitions_used: 0,
            rotation_attempts: Vec::new(),
            readiness_skips: Vec::new(),
            provider_capacity_key: "test-capacity".to_string(),
            candidate_artifacts: Vec::new(),
            retry_attempts: Vec::new(),
            source_workspace_root: source_root.map(|root| root.display().to_string()),
            _attempt_workspace: None,
            run_id: Some("reaped-harvest-test".to_string()),
            artifact_root: None,
            artifact_nonce: "test-artifact".to_string(),
            task_base_sha: Some(base),
            source_provenance: None,
            scratch: crate::controller_scratch::ControllerScratchAllocation {
                path: temp.join("controller-scratch"),
                lease_id: "test-lease-1".to_string(),
                index_path: temp.join("resources.json"),
            },
            adoption: None,
            join_handle: None,
        };
        std::fs::create_dir_all(&running.scratch.path).expect("scratch dir");
        running
    }

    #[test]
    fn existing_pr_attempt_ignores_divergent_local_head_and_harvests_agent_commit() {
        let temp = tempfile::tempdir().unwrap();
        let (source, base) = candidate_attempt_repo(temp.path());
        let remote = temp.path().join("remote.git");
        git(
            &source,
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                remote.to_str().unwrap(),
            ],
        );
        // Make the remote PR head a sibling of the unpublished local commit.
        git(
            &source,
            &["commit", "--allow-empty", "-m", "remote PR work"],
        );
        let remote_head = git(&source, &["rev-parse", "HEAD"]);
        git(
            &source,
            &["push", remote.to_str().unwrap(), "HEAD:refs/pull/42/head"],
        );
        git(&source, &["reset", "--hard", &base]);
        let base = remote_head;
        git(
            &source,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        std::fs::write(source.join("file.txt"), "unpublished local change\n").unwrap();
        git(&source, &["commit", "-am", "local branch work"]);
        let local = git(&source, &["rev-parse", "HEAD"]);
        let mut running =
            committed_harvest_running_task(temp.path(), &source, Some(&source), local.clone());
        running.request.workspace.task_url = Some("https://github.com/example/repo/pull/42".into());
        running.request.metadata = serde_json::json!({"cook_hydrate_dependencies": false});
        let scratch = temp.path().join("pr-attempt");
        std::fs::create_dir(&scratch).unwrap();
        let attempt = super::super::attempt_workspace::prepare_attempt_workspace(
            &mut running.request,
            Some(&local),
            None,
            &scratch,
        )
        .unwrap()
        .unwrap();
        let workspace = PathBuf::from(running.request.workspace.root.as_ref().unwrap());
        assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), base);
        assert_eq!(
            running.request.workspace.attempt.as_ref().unwrap().base_ref,
            base
        );
        assert_eq!(
            running.request.metadata["cook_pr_head_resolution"]["local_head"],
            local
        );
        std::fs::write(workspace.join("file.txt"), "agent change\n").unwrap();
        git(&workspace, &["commit", "-am", "agent change"]);
        let head = git(&workspace, &["rev-parse", "HEAD"]);
        running.task_base_sha = Some(base.clone());
        running._attempt_workspace = Some(attempt);
        let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
        harvest_candidate_commit(&mut outcome, &running).unwrap();
        let candidate = outcome.candidate.unwrap();
        assert_eq!(candidate.base_sha, base);
        assert_eq!(
            git(
                &workspace,
                &[
                    "rev-parse",
                    &format!("{}^{{tree}}", candidate.candidate_sha)
                ]
            ),
            git(&workspace, &["rev-parse", &format!("{head}^{{tree}}")])
        );
    }

    #[test]
    fn committed_candidate_is_harvested_when_declared_output_is_invalid() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("attempt-workspace");
        std::fs::create_dir(&workspace).expect("attempt workspace dir");
        git(&workspace, &["init", "--quiet", "-b", "main"]);
        git(&workspace, &["config", "user.email", "test@example.com"]);
        git(&workspace, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(workspace.join("file.txt"), "base\n").expect("base file");
        git(&workspace, &["add", "file.txt"]);
        git(&workspace, &["commit", "--quiet", "-m", "base"]);
        let base = git(&workspace, &["rev-parse", "HEAD"]);
        std::fs::write(workspace.join("file.txt"), "agent change\n").expect("agent edit");
        git(&workspace, &["commit", "--quiet", "-am", "agent change"]);
        let head = git(&workspace, &["rev-parse", "HEAD"]);
        let running = committed_harvest_running_task(temp.path(), &workspace, None, base.clone());

        // The provider committed a real change, but its declared review form
        // missed the structural schema, so the executor reported a recoverable
        // candidate rather than success.
        let mut outcome = committed_harvest_preflight_outcome("reaped-task".to_string());
        outcome.status = AgentTaskOutcomeStatus::CandidateRecoverable;
        outcome.failure_classification = Some(AgentTaskFailureClassification::ExecutionFailed);
        outcome.summary =
            Some("output 'review_form' did not satisfy its declared schema".to_string());

        harvest_candidate_commit(&mut outcome, &running).expect("harvest candidate");
        assert_candidate_patch(&outcome, &workspace);
        let candidate = outcome.candidate.as_ref().unwrap();
        assert_eq!(candidate.base_sha, base);
        assert_eq!(candidate.candidate_sha, head, "keeps the provider's commit");
        assert_eq!(outcome.status, AgentTaskOutcomeStatus::CandidateRecoverable);
    }

    #[test]
    fn cook_destination_commit_is_gated_without_provider_edits() {
        homeboy_core::test_support::with_isolated_home(|_| {
            use crate::agent_task_promotion::{
                promote, AgentTaskPromotionRequest, AgentTaskPromotionStatus,
            };
            let temp = tempfile::tempdir().unwrap();
            let (workspace, base) = candidate_attempt_repo(temp.path());
            std::fs::write(workspace.join("file.txt"), "finished\n").unwrap();
            git(&workspace, &["commit", "-am", "finished destination work"]);
            let head = git(&workspace, &["rev-parse", "HEAD"]);
            let mut running =
                committed_harvest_running_task(temp.path(), &workspace, None, base.clone());
            crate::agent_task::WorkspaceEvidence::BaseSnapshot.set(
                &mut running.request.metadata,
                serde_json::json!({"resolved_base": base, "destination_head": head}),
            );
            let preflight = prepare_committed_harvest(
                &running.request,
                None,
                &HarvestExecutionContext::default(),
            )
            .unwrap();
            assert_eq!(preflight.base_sha.as_deref(), Some(base.as_str()));
            let scratch = tempfile::tempdir().unwrap();
            let attempt = prepare_attempt_workspace(
                &mut running.request,
                preflight.base_sha.as_deref(),
                preflight.candidate_baseline.as_ref(),
                scratch.path(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(git(attempt.root(), &["rev-parse", "HEAD"]), head);
            // The provider inspects the finished commit and makes no edits or
            // patch declaration. Harvest must still supply the complete candidate.
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            crate::agent_task_provider::record_verified_unchanged_empty_attempt(&mut outcome);
            harvest_candidate_commit_with_bundle(&mut outcome, &running, true).unwrap();
            assert!(
                outcome.metadata[crate::agent_task::HOMEBOY_EMPTY_ATTEMPT_VERIFIED_KEY].is_null()
            );
            assert_eq!(outcome.candidate.as_ref().unwrap().candidate_sha, head);
            let plan = AgentTaskPlan::new("destination-plan", vec![running.request.clone()]);
            let run =
                crate::agent_task_lifecycle::submit_plan(&plan, Some("destination-run")).unwrap();
            let report = promote(AgentTaskPromotionRequest {
                source: serde_json::to_string(&outcome).unwrap(),
                source_run_id: Some(run.run_id),
                source_path: None,
                source_worktree_path: Some(workspace.clone()),
                base_ref: None,
                task_base_sha: Some(base),
                candidate_ref: None,
                to_worktree: workspace.display().to_string(),
                task_id: None,
                artifact_id: None,
                dry_run: false,
                gates: crate::agent_task_gate::VerifyGateOptions {
                    verify: vec!["test \"$(cat file.txt)\" = finished".into()],
                    ..Default::default()
                },
                provider_invocation: None,
                repository_integrity_evidence: None,
            })
            .unwrap();
            assert_eq!(report.status, AgentTaskPromotionStatus::Applied);
            assert!(!report.gate_results.is_empty());
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), head);
        });
    }

    #[test]
    fn feedback_on_a_green_unpublished_candidate_promotes() {
        use crate::agent_task_cook_loop::{evaluate_cook_loop, AgentTaskCookLoopOptions};
        use crate::agent_task_promotion::{
            promote, AgentTaskPromotionRequest, AgentTaskPromotionStatus,
        };

        homeboy_core::test_support::with_isolated_home(|home| {
            let temp = tempfile::tempdir().unwrap();
            let (workspace, base) = candidate_attempt_repo(temp.path());
            let mut running =
                committed_harvest_running_task(temp.path(), &workspace, None, base.clone());
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            outcome.status = AgentTaskOutcomeStatus::Succeeded;
            std::fs::write(workspace.join("file.txt"), "candidate\n").unwrap();
            harvest_candidate_commit_with_bundle(&mut outcome, &running, true).unwrap();
            git(&workspace, &["reset", "--hard", &base]);

            let promote_attempt = |plan_id: &str,
                                   run_id: &str,
                                   request: &AgentTaskRequest,
                                   outcome: &AgentTaskOutcome| {
                let plan = AgentTaskPlan::new(plan_id, vec![request.clone()]);
                let run = crate::agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
                promote(AgentTaskPromotionRequest {
                    source: serde_json::to_string(outcome).unwrap(),
                    source_run_id: Some(run.run_id),
                    source_path: None,
                    source_worktree_path: Some(workspace.clone()),
                    base_ref: None,
                    task_base_sha: Some(base.clone()),
                    candidate_ref: None,
                    to_worktree: workspace.display().to_string(),
                    task_id: None,
                    artifact_id: None,
                    dry_run: false,
                    gates: crate::agent_task_gate::VerifyGateOptions {
                        verify: vec!["grep -qx candidate file.txt".into()],
                        ..Default::default()
                    },
                    provider_invocation: None,
                    repository_integrity_evidence: None,
                })
                .unwrap()
            };
            let first = promote_attempt("first-plan", "first-run", &running.request, &outcome);
            assert_eq!(first.status, AgentTaskPromotionStatus::Applied);
            assert!(!first.gate_results.is_empty());
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), base);
            assert_eq!(
                git(&workspace, &["diff", "--cached", "--name-only"]),
                "file.txt"
            );

            let mut request = evaluate_cook_loop(AgentTaskCookLoopOptions {
                source_request: running.request.clone(),
                promotion_report: first.clone(),
                attempt: 1,
                max_attempts: 2,
                source_run_id: Some("first-run".into()),
                current_diff: String::new(),
                review_form: None,
                metadata: serde_json::json!({"pending_operator_feedback": true}),
                previous_failure_set: None,
            })
            .follow_up_request
            .expect("green Cook has pending feedback");
            let baseline = crate::agent_task_service::materialize_follow_up_baseline_in_root(
                &first,
                home.path(),
                "first-run",
                &request.task_id,
            )
            .unwrap();
            request.workspace.root = Some(baseline.path.display().to_string());
            let preflight = prepare_committed_harvest(
                &request,
                Some(baseline.capability()),
                &HarvestExecutionContext::default(),
            )
            .unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let attempt = prepare_attempt_workspace(
                &mut request,
                preflight.base_sha.as_deref(),
                preflight.candidate_baseline.as_ref(),
                scratch.path(),
            )
            .unwrap()
            .unwrap();
            assert_ne!(
                attempt.base_sha(),
                base,
                "attempt starts on the internal baseline"
            );
            std::fs::write(attempt.root().join("feedback.txt"), "feedback\n").unwrap();
            running.task_id = request.task_id.clone();
            running.request = request;
            running.task_base_sha = Some(attempt.base_sha().into());
            running.run_id = Some("second-run".into());
            running.attempt = 2;
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            outcome.status = AgentTaskOutcomeStatus::Succeeded;
            harvest_candidate_commit_with_bundle(&mut outcome, &running, true).unwrap();

            let second = promote_attempt("second-plan", "second-run", &running.request, &outcome);
            assert_eq!(second.status, AgentTaskPromotionStatus::Applied);
            let candidate = outcome.candidate.unwrap();
            assert_eq!(candidate.base_sha, base);
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), base);
            assert_eq!(git(&workspace, &["write-tree"]), candidate.tree_sha);
            assert_eq!(
                git(&workspace, &["diff", "--cached", "--name-only"]),
                "feedback.txt\nfile.txt"
            );
        });
    }

    #[test]
    fn gate_feedback_harvest_promotes_over_the_staged_baseline_only() {
        homeboy_core::test_support::with_isolated_home(|_| {
            use crate::agent_task_promotion::{
                promote, AgentTaskPromotionRequest, AgentTaskPromotionStatus,
            };
            let temp = tempfile::tempdir().unwrap();
            let (workspace, base) = candidate_attempt_repo(temp.path());
            let mut running =
                committed_harvest_running_task(temp.path(), &workspace, None, base.clone());
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            outcome.status = AgentTaskOutcomeStatus::Succeeded;
            std::fs::write(workspace.join("file.txt"), "candidate\n").unwrap();
            git(&workspace, &["commit", "-am", "initial agent candidate"]);
            harvest_candidate_commit_with_bundle(&mut outcome, &running, true).unwrap();
            git(&workspace, &["reset", "--hard", &base]);
            let plan = AgentTaskPlan::new("first-plan", vec![running.request.clone()]);
            let first = crate::agent_task_lifecycle::submit_plan(&plan, Some("first-run")).unwrap();
            let options =
                |outcome: &AgentTaskOutcome, run_id: &str, fail: bool| AgentTaskPromotionRequest {
                    source: serde_json::to_string(outcome).unwrap(),
                    source_run_id: Some(run_id.into()),
                    source_path: None,
                    source_worktree_path: Some(workspace.clone()),
                    base_ref: None,
                    task_base_sha: Some(base.clone()),
                    candidate_ref: None,
                    to_worktree: workspace.display().to_string(),
                    task_id: None,
                    artifact_id: None,
                    dry_run: false,
                    gates: crate::agent_task_gate::VerifyGateOptions {
                        verify: vec![if fail {
                            "test \"$(cat file.txt)\" != candidate"
                        } else {
                            "exit 0"
                        }
                        .into()],
                        ..Default::default()
                    },
                    provider_invocation: None,
                    repository_integrity_evidence: None,
                };
            let failed = promote(options(&outcome, &first.run_id, true)).unwrap();
            assert_eq!(
                failed.status,
                AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
            );
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), base);
            let feedback = failed.gate_feedback_baseline.clone().unwrap();
            assert!(!feedback.current_diff.is_empty());

            let mut request = gate_feedback_request(&workspace, feedback.current_diff);
            request.inputs["cook_loop"]["candidate_commit"] =
                failed.provenance["candidate_commit"].clone();
            let preflight =
                prepare_committed_harvest(&request, None, &HarvestExecutionContext::default())
                    .unwrap();
            let scratch = tempfile::tempdir().unwrap();
            let attempt = prepare_attempt_workspace(
                &mut request,
                preflight.base_sha.as_deref(),
                preflight.candidate_baseline.as_ref(),
                scratch.path(),
            )
            .unwrap()
            .unwrap();
            let attempt_root = PathBuf::from(request.workspace.root.as_deref().unwrap());
            std::fs::write(attempt_root.join("file.txt"), "corrected\n").unwrap();
            git(&attempt_root, &["add", "file.txt"]);
            git(&attempt_root, &["commit", "-m", "fix deterministic gate"]);
            assert_eq!(
                git(&attempt_root, &["rev-parse", "HEAD^"]),
                outcome.candidate.as_ref().unwrap().candidate_sha
            );
            // The agent also merges trunk, which moved past the base (#17346).
            let remediated = git(&attempt_root, &["rev-parse", "HEAD"]);
            git(&attempt_root, &["checkout", "-q", "-b", "trunk", &base]);
            std::fs::write(attempt_root.join("trunk.txt"), "trunk\n").unwrap();
            git(&attempt_root, &["add", "trunk.txt"]);
            git(&attempt_root, &["commit", "-qm", "trunk moved"]);
            let trunk = git(&attempt_root, &["rev-parse", "HEAD"]);
            git(&attempt_root, &["checkout", "-q", "--detach", &remediated]);
            git(&attempt_root, &["merge", "-q", "--no-edit", "trunk"]);
            let corrected_tree = git(&attempt_root, &["rev-parse", "HEAD^{tree}"]);
            running.request = request;
            // The real follow-up can start from a clean derived checkout of
            // attempt 1, so its task base is the internal candidate commit.
            running.task_base_sha = Some(attempt.base_sha().into());
            running.run_id = Some("second-run".into());
            running.attempt = 2;
            harvest_candidate_commit_with_bundle(&mut outcome, &running, true).unwrap();
            let plan = AgentTaskPlan::new("second-plan", vec![running.request.clone()]);
            let second =
                crate::agent_task_lifecycle::submit_plan(&plan, Some("second-run")).unwrap();

            let mut preview = options(&outcome, &second.run_id, false);
            preview.dry_run = true;
            promote(preview).expect("corrected feedback candidate is admissible");
            assert_eq!(outcome.candidate.as_ref().unwrap().base_sha, base);
            assert_eq!(outcome.candidate.as_ref().unwrap().tree_sha, corrected_tree);
            assert!(!git(
                &attempt_root,
                &[
                    "diff",
                    &base,
                    &outcome.candidate.as_ref().unwrap().candidate_sha
                ]
            )
            .is_empty());
            assert_eq!(
                git(
                    &attempt_root,
                    &[
                        "rev-parse",
                        &format!("{}^", outcome.candidate.as_ref().unwrap().candidate_sha)
                    ]
                ),
                base
            );
            // Flattened onto the base, the candidate keeps trunk as a parent.
            assert_eq!(
                git(
                    &attempt_root,
                    &[
                        "rev-parse",
                        &format!("{}^2", outcome.candidate.as_ref().unwrap().candidate_sha)
                    ]
                ),
                trunk
            );

            std::fs::write(workspace.join("unrelated.txt"), "user bytes\n").unwrap();
            let error = promote(options(&outcome, &second.run_id, false)).unwrap_err();
            assert!(
                error
                    .message
                    .contains("differs from the adopted immutable commit"),
                "{error}"
            );
            assert_eq!(
                std::fs::read_to_string(workspace.join("unrelated.txt")).unwrap(),
                "user bytes\n"
            );
            std::fs::remove_file(workspace.join("unrelated.txt")).unwrap();
            // The same bytes unstaged are not the recorded promotion baseline.
            git(&workspace, &["reset", "--mixed", &base]);
            assert!(promote(options(&outcome, &second.run_id, false))
                .unwrap_err()
                .message
                .contains("index differs"));
            git(&workspace, &["add", "--all"]);
            // A real branch commit is a HEAD move, not feedback.
            git(
                &workspace,
                &["commit", "--allow-empty", "-m", "external move"],
            );
            assert!(promote(options(&outcome, &second.run_id, false))
                .unwrap_err()
                .message
                .contains("differs from the candidate base"));
            git(&workspace, &["reset", "--soft", &base]);
            let promoted = promote(options(&outcome, &second.run_id, false)).unwrap();
            assert_eq!(promoted.status, AgentTaskPromotionStatus::Applied);
            assert_eq!(
                std::fs::read_to_string(workspace.join("file.txt")).unwrap(),
                "corrected\n"
            );
            assert_eq!(
                git(&workspace, &["write-tree"]),
                outcome.candidate.as_ref().unwrap().tree_sha
            );
            assert_eq!(git(&workspace, &["rev-parse", "HEAD"]), base);
            // The destination stages the merge as Git does: committing there ships it.
            assert_eq!(git(&workspace, &["rev-parse", "MERGE_HEAD"]), trunk);
            assert!(git(
                &workspace,
                &["log", "--format=%s", &format!("{base}..HEAD")]
            )
            .is_empty());
            git(&workspace, &["commit", "-m", "corrected"]);
            assert_eq!(
                git(
                    &workspace,
                    &[
                        "log",
                        "--first-parent",
                        "--format=%s",
                        &format!("{base}..HEAD")
                    ]
                ),
                "corrected"
            );
            assert_eq!(git(&workspace, &["rev-parse", "HEAD^2"]), trunk);
            assert!(!git(
                &workspace,
                &["log", "--format=%ae", &format!("{base}..HEAD")]
            )
            .contains("homeboy@localhost"));
        });
    }

    fn candidate_attempt_repo(temp: &Path) -> (PathBuf, String) {
        let workspace = temp.join("attempt-workspace");
        std::fs::create_dir(&workspace).expect("attempt workspace dir");
        git(&workspace, &["init", "--quiet", "-b", "main"]);
        git(&workspace, &["config", "user.email", "test@example.com"]);
        git(&workspace, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(workspace.join(".gitignore"), "ignored.txt\n").expect("gitignore");
        std::fs::write(workspace.join("file.txt"), "base\n").expect("base file");
        git(&workspace, &["add", "."]);
        git(&workspace, &["commit", "--quiet", "-m", "base"]);
        let base = git(&workspace, &["rev-parse", "HEAD"]);
        (workspace, base)
    }

    fn harvested_candidate(running: &RunningTask) -> Option<crate::agent_task::AgentTaskCandidate> {
        let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
        outcome.status = AgentTaskOutcomeStatus::Succeeded;
        harvest_candidate_commit(&mut outcome, running).expect("harvest candidate commit");
        outcome.candidate
    }

    /// `git write-tree` of the final worktree state, staged in the real index
    /// only after harvest so the oracle cannot share harvest's mechanism.
    fn final_worktree_tree(workspace: &Path) -> String {
        git(workspace, &["add", "--all"]);
        git(workspace, &["write-tree"])
    }

    #[test]
    fn harvest_keeps_generated_paths_at_base() {
        let temp = tempfile::tempdir().unwrap();
        let (workspace, _) = candidate_attempt_repo(temp.path());
        std::fs::create_dir(workspace.join("dist")).unwrap();
        std::fs::write(
            workspace.join(".gitattributes"),
            "dist/*.mjs linguist-generated\n",
        )
        .unwrap();
        std::fs::write(workspace.join("dist/x.mjs"), "base bundle\n").unwrap();
        git(&workspace, &["add", "."]);
        git(&workspace, &["commit", "-m", "track bundle"]);
        let base = git(&workspace, &["rev-parse", "HEAD"]);

        std::fs::write(workspace.join("dist/x.mjs"), "rebuilt bundle\n").unwrap();
        assert!(
            candidate_from_workspace(&workspace, &base, "generated-only", None)
                .unwrap()
                .is_none()
        );
        std::fs::write(workspace.join("file.txt"), "source change\n").unwrap();
        git(&workspace, &["add", "."]);
        git(
            &workspace,
            &["commit", "-m", "provider committed a rebuild"],
        );
        let committed = candidate_from_workspace(&workspace, &base, "committed", None)
            .unwrap()
            .unwrap();
        std::fs::remove_file(workspace.join("dist/x.mjs")).unwrap();
        std::fs::write(workspace.join("dist/new.mjs"), "new bundle\n").unwrap();
        let dirty = candidate_from_workspace(&workspace, &base, "dirty", None)
            .unwrap()
            .unwrap();
        assert_eq!(committed.tree_sha, dirty.tree_sha);
        assert_eq!(
            git(&workspace, &["diff", "--name-only", &base, &dirty.tree_sha]),
            "file.txt"
        );
        assert_eq!(git(&workspace, &["show", ":dist/x.mjs"]), "rebuilt bundle");
        assert!(!workspace.join("dist/x.mjs").exists());
        assert!(workspace.join("dist/new.mjs").exists());
    }

    #[test]
    fn related_rebased_heads_are_merged_but_orphan_heads_are_refused() {
        for case in ["dirty_rebase", "clean_rebase", "feedback_rebase", "orphan"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let (workspace, old_trunk) = candidate_attempt_repo(temp.path());
            git(&workspace, &["checkout", "-b", "destination"]);
            std::fs::write(workspace.join("branch.txt"), "branch change\n").unwrap();
            git(&workspace, &["add", "."]);
            git(&workspace, &["commit", "-m", "prior candidate"]);
            let base = git(&workspace, &["rev-parse", "HEAD"]);
            git(&workspace, &["checkout", "-b", "new-trunk", &old_trunk]);
            std::fs::write(workspace.join("trunk.txt"), "new trunk\n").unwrap();
            git(&workspace, &["add", "."]);
            git(&workspace, &["commit", "-m", "advance trunk"]);
            let new_trunk = git(&workspace, &["rev-parse", "HEAD"]);
            git(&workspace, &["checkout", "destination"]);
            if case == "orphan" {
                git(&workspace, &["checkout", "--orphan", "unrelated"]);
                git(&workspace, &["commit", "-m", "unrelated root"]);
            } else {
                git(&workspace, &["rebase", "new-trunk"]);
            }
            let head = git(&workspace, &["rev-parse", "HEAD"]);
            assert!(!git_is_ancestor(&workspace, &base, &head).unwrap());
            if case == "dirty_rebase" || case == "feedback_rebase" {
                std::fs::write(workspace.join("uncommitted.txt"), "agent work\n").unwrap();
            }
            let result = if case == "clean_rebase" {
                candidate_from_committed_head(&workspace, &base, None, None, "rebase-test", None)
            } else {
                candidate_from_workspace_with_parent(
                    &workspace,
                    &base,
                    None,
                    None,
                    "rebase-test",
                    (case == "feedback_rebase").then_some(base.as_str()),
                    None,
                )
            };
            if case == "orphan" {
                assert!(matches!(result, Err(HarvestError::UnrelatedHead { .. })));
                assert!(matches!(
                    candidate_from_committed_head(
                        &workspace,
                        &base,
                        None,
                        None,
                        "orphan-test",
                        None
                    ),
                    Err(HarvestError::UnrelatedHead { .. })
                ));
                continue;
            }
            let candidate = result.expect(case).expect("candidate");
            let sha = &candidate.candidate_sha;
            assert_eq!(
                git(&workspace, &["show", "-s", "--format=%P", sha]),
                format!("{base} {head}")
            );
            assert!(git_is_ancestor(&workspace, &base, sha).unwrap());
            assert!(git_is_ancestor(&workspace, &new_trunk, sha).unwrap());
            assert_eq!(
                git(&workspace, &["show", &format!("{sha}:trunk.txt")]),
                "new trunk"
            );
            assert_eq!(
                git(&workspace, &["show", &format!("{sha}:branch.txt")]),
                "branch change"
            );
            if case != "clean_rebase" {
                assert_eq!(
                    git(&workspace, &["show", &format!("{sha}:uncommitted.txt")]),
                    "agent work"
                );
            }
            assert_eq!(candidate.tree_sha, final_worktree_tree(&workspace));
            let running = committed_harvest_running_task(temp.path(), &workspace, None, base);
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            harvest_candidate_commit(&mut outcome, &running).expect("harvest outcome");
            assert_eq!(
                outcome.metadata["candidate_harvest_shape"],
                "rebased_head_merged"
            );
            assert_eq!(outcome.metadata["candidate_rebased_head_sha"], head);
        }
    }

    /// #16527: a PR rework that merged the moved target branch (with its
    /// release changelog commit) is a merge-shaped candidate, and its gates
    /// diff only the PR's own changes, even when this checkout's target ref is
    /// older than the target the provider merged.
    #[test]
    fn pr_rework_merging_the_moved_target_keeps_both_parents_and_gates_only_pr_changes() {
        for case in ["merge_commit", "dirty_merge_commit", "staged_merge"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let (workspace, _) = candidate_attempt_repo(temp.path());
            std::fs::create_dir_all(workspace.join("docs")).unwrap();
            std::fs::write(workspace.join("docs/CHANGELOG.md"), "# v1\n").unwrap();
            std::fs::write(workspace.join("tests.txt"), "base test\n").unwrap();
            git(&workspace, &["add", "."]);
            git(&workspace, &["commit", "-m", "release: v1"]);
            // The checkout's target ref was fetched before the target moved.
            let stale_target = git(&workspace, &["rev-parse", "HEAD"]);
            git(
                &workspace,
                &["update-ref", "refs/remotes/origin/main", &stale_target],
            );
            git(&workspace, &["checkout", "-b", "pr"]);
            std::fs::write(workspace.join("feature.txt"), "pr feature\n").unwrap();
            std::fs::write(workspace.join("tests.txt"), "base test\npr test\n").unwrap();
            git(&workspace, &["add", "."]);
            git(&workspace, &["commit", "-m", "feat: pr"]);
            let pr_head = git(&workspace, &["rev-parse", "HEAD"]);
            git(&workspace, &["checkout", "main"]);
            std::fs::write(workspace.join("docs/CHANGELOG.md"), "# v2\n# v1\n").unwrap();
            std::fs::write(workspace.join("trunk.txt"), "trunk\n").unwrap();
            std::fs::write(workspace.join("tests.txt"), "base test\ntrunk test\n").unwrap();
            git(&workspace, &["add", "."]);
            git(&workspace, &["commit", "-m", "release: v2"]);
            let target = git(&workspace, &["rev-parse", "HEAD"]);

            // The provider merges the target into the PR head and resolves
            // the conflict both sides made in the same file.
            git(&workspace, &["checkout", "--detach", &pr_head]);
            let merge = homeboy_core::git::run_git_output(
                &workspace,
                &["merge", "--no-ff", "--no-edit", "main"],
                "inspect harvest workspace",
            )
            .unwrap();
            assert!(!merge.status.success(), "the fixture merge conflicts");
            std::fs::write(
                workspace.join("tests.txt"),
                "base test\npr test\ntrunk test\n",
            )
            .unwrap();
            git(&workspace, &["add", "tests.txt"]);
            if case != "staged_merge" {
                git(&workspace, &["commit", "--no-edit"]);
            }
            if case == "dirty_merge_commit" {
                std::fs::write(workspace.join("feature.txt"), "reworked\n").unwrap();
            }

            let mut running =
                committed_harvest_running_task(temp.path(), &workspace, None, pr_head.clone());
            running.request.workspace.task_url =
                Some("https://github.com/example/repo/pull/42".into());
            let candidate = harvested_candidate(&running).expect(case);
            let sha = candidate.candidate_sha.as_str();
            assert_eq!(candidate.base_sha, pr_head);
            assert_eq!(candidate.tree_sha, final_worktree_tree(&workspace));
            let merge_commit = if case == "dirty_merge_commit" {
                git(&workspace, &["rev-parse", &format!("{sha}^")])
            } else {
                sha.to_string()
            };
            assert_eq!(
                git(&workspace, &["show", "-s", "--format=%P", &merge_commit]),
                format!("{pr_head} {target}"),
                "{case}: the merge keeps the PR head and the target as parents"
            );
            assert_eq!(
                homeboy_core::git::merged_parents(&workspace, &pr_head, sha).unwrap(),
                vec![target.clone()],
                "{case}"
            );

            let gate_base = crate::agent_task_service::rebased_gate_base(
                &workspace,
                &pr_head,
                sha,
                Some("main"),
            );
            assert_eq!(gate_base, target, "{case}");
            assert_eq!(
                git(
                    &workspace,
                    &["diff", "--name-only", &format!("{gate_base}...{sha}")]
                ),
                "feature.txt\ntests.txt",
                "{case}: the target's changelog and files are not candidate edits"
            );
        }
    }

    /// #19697, #21353: isolate the agent's change after a fast-forward or
    /// merge, and refuse to replay it when there is no single upstream tip
    /// or when the delta conflicts with the base.
    #[test]
    fn upstream_commits_the_provider_fetched_are_not_candidate_work() {
        for case in [
            "nested_roots",
            "divergent_roots",
            "committed",
            "dirty",
            "conflict",
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let (workspace, base) = fetched_upstream_attempt(temp.path());
            if matches!(case, "nested_roots" | "divergent_roots") {
                assert_merged_upstream_roots(&workspace, &base, case == "divergent_roots");
                continue;
            }
            let touched = if case == "conflict" {
                "upstream.txt"
            } else {
                "file.txt"
            };
            std::fs::write(workspace.join(touched), "agent change\n").unwrap();
            if case != "dirty" {
                git(&workspace, &["commit", "--quiet", "-am", "agent change"]);
            }
            let running =
                committed_harvest_running_task(temp.path(), &workspace, None, base.clone());
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            outcome.status = AgentTaskOutcomeStatus::Succeeded;
            let result = harvest_candidate_commit(&mut outcome, &running);
            if case == "conflict" {
                // #20203: a delta that conflicts with the pinned base is kept
                // as a recoverable candidate on the agent's real starting
                // commit, never discarded as a failure.
                let error = result.expect_err("a conflicting delta is not re-anchored");
                let recoverable = committed_harvest_failure(outcome, error);
                assert_eq!(
                    recoverable.status,
                    AgentTaskOutcomeStatus::CandidateRecoverable
                );
                let upstream_tip = git(&workspace, &["rev-parse", "origin/main"]);
                let agent_head = git(&workspace, &["rev-parse", "HEAD"]);
                let candidate = recoverable.candidate.clone().expect("kept candidate");
                assert_eq!(candidate.base_sha, upstream_tip);
                assert_eq!(candidate.candidate_sha, agent_head);
                assert_eq!(
                    git(
                        &workspace,
                        &["rev-parse", "refs/homeboy/candidates/reaped-harvest-test"]
                    ),
                    agent_head,
                    "the agent's commit is pinned"
                );
                let diagnostic = recoverable.diagnostics.last().expect("diagnostic");
                assert_eq!(diagnostic.class, "agent_task.candidate_replay_conflict");
                assert_eq!(
                    diagnostic.data["delivery_blocker"],
                    crate::agent_task_service::CookDeliveryBlockerCode::BaseConflict.as_str()
                );
                assert_eq!(
                    diagnostic.data["paths"],
                    serde_json::json!(["upstream.txt"])
                );
                assert_eq!(diagnostic.data["upstream_commits"][0], upstream_tip);
                assert_eq!(
                    recoverable.metadata["candidate_harvest_shape"],
                    "upstream_replay_conflict"
                );
                let patch =
                    std::fs::read_to_string(recoverable.artifacts[0].path.as_ref().unwrap())
                        .unwrap();
                assert!(patch.contains("upstream.txt"), "{patch}");
                assert!(
                    !patch.contains("new file"),
                    "only the agent's delta: {patch}"
                );
                continue;
            }
            result.expect(case);
            let candidate = outcome.candidate.clone().expect("candidate");
            let sha = &candidate.candidate_sha;
            assert_eq!(candidate.base_sha, base);
            assert_eq!(
                git(&workspace, &["diff", "--name-only", &base, sha]),
                "file.txt",
                "{case}: only the agent's path"
            );
            assert_eq!(
                git(&workspace, &["show", "-s", "--format=%P", sha]),
                base,
                "{case}: the candidate is re-anchored on the pinned base"
            );
            assert_eq!(
                git(&workspace, &["show", &format!("{sha}:file.txt")]),
                "agent change"
            );
            assert_eq!(
                outcome.metadata["candidate_harvest_shape"],
                "upstream_reanchored"
            );
            let patch =
                std::fs::read_to_string(outcome.artifacts[0].path.as_ref().unwrap()).unwrap();
            assert!(!patch.contains("upstream.txt"), "{case}: {patch}");
        }
    }

    /// #21353: the Cook base predates the PR fork, and the agent merges a
    /// newer target. The two upstream parents need not be independent.
    fn assert_merged_upstream_roots(workspace: &Path, base: &str, divergent: bool) {
        let mut fork = git(workspace, &["rev-parse", "HEAD"]);
        std::fs::write(workspace.join("target.txt"), "new target work\n").unwrap();
        git(workspace, &["add", "target.txt"]);
        git(workspace, &["commit", "-m", "advance target"]);
        let tip = git(workspace, &["rev-parse", "HEAD"]);
        git(workspace, &["update-ref", "refs/remotes/origin/main", &tip]);
        if divergent {
            git(workspace, &["checkout", "-b", "other-upstream", base]);
            std::fs::write(workspace.join("other.txt"), "other upstream work\n").unwrap();
            git(workspace, &["add", "other.txt"]);
            git(workspace, &["commit", "-m", "advance other upstream"]);
            fork = git(workspace, &["rev-parse", "HEAD"]);
            git(
                workspace,
                &["update-ref", "refs/remotes/origin/other", &fork],
            );
        }
        git(workspace, &["checkout", "-b", "pr", &fork]);
        std::fs::write(workspace.join("pr.txt"), "published PR work\n").unwrap();
        git(workspace, &["add", "pr.txt"]);
        git(workspace, &["commit", "-m", "published PR work"]);
        let own_ref = "refs/remotes/origin/pr";
        git(workspace, &["update-ref", own_ref, "HEAD"]);
        std::fs::write(workspace.join("file.txt"), "agent work\n").unwrap();
        git(workspace, &["commit", "-am", "agent work"]);
        git(workspace, &["merge", "--no-ff", "--no-edit", "origin/main"]);
        let head = git(workspace, &["rev-parse", "HEAD"]);

        let result = upstream_advance(workspace, base, &head, Some(own_ref));
        if divergent {
            let Err(HarvestError::CandidateBaseAdvanced { reason, .. }) = result else {
                panic!("divergent upstream roots must be refused, got {result:?}");
            };
            assert!(reason.contains(&fork) && reason.contains(&tip), "{reason}");
            return;
        }
        let advance = result.expect("nested upstream roots are accepted").unwrap();
        assert_eq!(advance.tip, tip);
        assert_eq!(advance.commits, vec![tip, fork]);
        let tree = replay_agent_delta(workspace, &advance, base, &head).expect("replay PR work");
        assert_eq!(
            git(workspace, &["diff", "--name-only", base, &tree]),
            "file.txt\npr.txt"
        );
        assert_eq!(
            git(workspace, &["show", &format!("{tree}:file.txt")]),
            "agent work"
        );
        assert_eq!(
            git(workspace, &["show", &format!("{tree}:pr.txt")]),
            "published PR work"
        );
    }

    /// An attempt pinned on `base` (which tracks a generated `dist/x.mjs`)
    /// whose provider fetched and fast-forwarded onto an upstream commit
    /// adding `upstream.txt`.
    fn fetched_upstream_attempt(temp: &Path) -> (PathBuf, String) {
        let (workspace, _) = candidate_attempt_repo(temp);
        std::fs::create_dir(workspace.join("dist")).unwrap();
        std::fs::write(
            workspace.join(".gitattributes"),
            "dist/*.mjs linguist-generated\n",
        )
        .unwrap();
        std::fs::write(workspace.join("dist/x.mjs"), "base bundle\n").unwrap();
        git(&workspace, &["add", "."]);
        git(&workspace, &["commit", "--quiet", "-m", "track bundle"]);
        let base = git(&workspace, &["rev-parse", "HEAD"]);
        let remote = temp.join("remote.git");
        let remote_arg = remote.to_str().unwrap();
        git(
            temp,
            &["init", "--quiet", "--bare", "-b", "main", remote_arg],
        );
        git(&workspace, &["remote", "add", "origin", remote_arg]);
        git(&workspace, &["push", "--quiet", "origin", "main"]);
        // Upstream moves on in another clone.
        let upstream = temp.join("upstream");
        git(
            temp,
            &["clone", "--quiet", remote_arg, upstream.to_str().unwrap()],
        );
        git(&upstream, &["config", "user.email", "up@example.com"]);
        git(&upstream, &["config", "user.name", "Upstream"]);
        std::fs::write(upstream.join("upstream.txt"), "release\n").unwrap();
        git(&upstream, &["add", "."]);
        git(&upstream, &["commit", "--quiet", "-m", "release: upstream"]);
        git(&upstream, &["push", "--quiet", "origin", "main"]);
        // The provider fetches and fast-forwards, then does its work.
        git(&workspace, &["fetch", "--quiet", "origin"]);
        git(
            &workspace,
            &["merge", "--ff-only", "--quiet", "origin/main"],
        );
        (workspace, base)
    }

    /// #20391: uncommitted work that conflicts with the pinned base is kept
    /// as a candidate built like any other (the request's identity and
    /// message, generated paths filtered) and recorded as the run's
    /// `base_conflict` delivery blocker, on which recovery stops instead of
    /// continuing or publishing the candidate.
    #[test]
    fn harvest_conflict_on_uncommitted_work_keeps_a_real_candidate_for_repair() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (workspace, base) = fetched_upstream_attempt(temp.path());
        std::fs::write(workspace.join("upstream.txt"), "agent change\n").unwrap();
        std::fs::write(workspace.join("dist/x.mjs"), "rebuilt bundle\n").unwrap();
        let mut running = committed_harvest_running_task(temp.path(), &workspace, None, base);
        running.request.workspace.candidate_commit = Some(AgentTaskCandidateCommit {
            author_name: "Operator Person".to_string(),
            author_email: "operator@example.test".to_string(),
            message: "fix: agent change".to_string(),
            explicit_message: true,
        });
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
        let run_id = running.run_id.clone().unwrap();
        store
            .submit_plan_with_runtime_admission(
                &AgentTaskPlan::new("conflict-plan", vec![running.request.clone()]),
                &run_id,
                |_| Ok(serde_json::json!({})),
            )
            .unwrap();
        let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
        outcome.status = AgentTaskOutcomeStatus::Succeeded;

        let error = harvest_candidate_commit_in_store(&mut outcome, &running, Some(&store))
            .expect_err("a conflicting delta is not re-anchored");
        let recoverable = committed_harvest_failure(outcome, error);

        assert_eq!(
            recoverable.status,
            AgentTaskOutcomeStatus::CandidateRecoverable
        );
        let candidate = recoverable.candidate.clone().expect("kept candidate");
        let sha = candidate.candidate_sha.as_str();
        let upstream_tip = git(&workspace, &["rev-parse", "origin/main"]);
        assert_eq!(candidate.base_sha, upstream_tip);
        assert_eq!(
            git(&workspace, &["show", "-s", "--format=%P", sha]),
            upstream_tip
        );
        assert_eq!(
            git(
                &workspace,
                &["show", "-s", "--format=%an <%ae>|%cn <%ce>|%B", sha]
            ),
            "Operator Person <operator@example.test>|Operator Person <operator@example.test>|fix: agent change"
        );
        assert_eq!(
            git(&workspace, &["show", &format!("{sha}:upstream.txt")]),
            "agent change"
        );
        assert_eq!(
            git(&workspace, &["show", &format!("{sha}:dist/x.mjs")]),
            "base bundle",
            "generated paths stay at the candidate's base"
        );
        assert_eq!(
            git(&workspace, &["rev-parse", &format!("{sha}^{{tree}}")]),
            candidate.tree_sha
        );
        assert_eq!(
            git(
                &workspace,
                &["rev-parse", "refs/homeboy/candidates/reaped-harvest-test"]
            ),
            sha,
            "the kept candidate is pinned"
        );

        let record = store.read_record(&run_id).unwrap();
        let blocker = record
            .cook_delivery()
            .delivery()
            .and_then(|delivery| delivery.blocker)
            .expect("the conflict is a recorded delivery blocker");
        assert_eq!(
            blocker.code,
            crate::agent_task_service::CookDeliveryBlockerCode::BaseConflict
        );
        assert_eq!(blocker.paths, vec!["upstream.txt".to_string()]);
        // A recorded replay conflict requires target repair even if the
        // retained candidate's own gates passed.
        drop(store);
        drop(context);
        for (verified_unpublished, without_blocker) in [
            (
                false,
                crate::agent_task_service::CookRecoveryStep::Continue { rearm: false },
            ),
            (true, crate::agent_task_service::CookRecoveryStep::Publish),
        ] {
            let mut inputs = crate::agent_task_service::CookRecoveryInputs {
                run_state: Some(
                    crate::agent_task_lifecycle::CookRunState::settled_as_for_test(
                        "candidate_recoverable",
                    ),
                ),
                recovery_legal: true,
                run_id: &run_id,
                verified_unpublished,
                ..Default::default()
            };
            assert_eq!(
                crate::agent_task_service::cook_recovery_step(&inputs),
                without_blocker
            );
            inputs.delivery_blocker = Some(&blocker);
            assert_eq!(
                crate::agent_task_service::cook_recovery_step(&inputs),
                crate::agent_task_service::CookRecoveryStep::RepairTarget
            );
        }
    }

    #[test]
    fn dirty_attempt_harvests_one_candidate_commit_without_touching_the_provider_index() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (workspace, base) = candidate_attempt_repo(temp.path());
        std::fs::write(workspace.join("file.txt"), "staged\n").expect("staged edit");
        git(&workspace, &["add", "file.txt"]);
        std::fs::write(workspace.join("file.txt"), "agent change\n").expect("modified");
        std::fs::write(workspace.join("new.txt"), "untracked\n").expect("untracked");
        std::fs::write(workspace.join("ignored.txt"), "ignored\n").expect("ignored");
        let index_before = std::fs::read(workspace.join(".git/index")).expect("index");
        let running = committed_harvest_running_task(temp.path(), &workspace, None, base.clone());

        let candidate = harvested_candidate(&running).expect("dirty attempt has a candidate");

        assert_eq!(
            std::fs::read(workspace.join(".git/index")).expect("index"),
            index_before,
            "harvest must never write the provider's index (#13448)"
        );
        assert_eq!(candidate.base_sha, base);
        let head = git(&workspace, &["rev-parse", "HEAD"]);
        assert_eq!(
            git(
                &workspace,
                &["rev-parse", &format!("{}^", candidate.candidate_sha)]
            ),
            head
        );
        assert_eq!(
            git(
                &workspace,
                &["rev-parse", "refs/homeboy/candidates/reaped-harvest-test"]
            ),
            candidate.candidate_sha
        );
        assert_eq!(
            git(
                &workspace,
                &[
                    "rev-parse",
                    &format!("{}^{{tree}}", candidate.candidate_sha)
                ]
            ),
            candidate.tree_sha
        );
        assert_eq!(candidate.tree_sha, final_worktree_tree(&workspace));
        assert_eq!(
            git(
                &workspace,
                &["show", &format!("{}:new.txt", candidate.candidate_sha)]
            ),
            "untracked"
        );
    }

    /// #19525: the candidate commit carries the destination checkout's
    /// configured identity and a subject from the task goal, recorded on the
    /// controller and carried on the request, not `Homeboy <homeboy@localhost>`.
    #[test]
    fn candidate_commit_uses_destination_identity_and_task_message() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (workspace, base) = candidate_attempt_repo(temp.path());
        let destination = temp.path().join("destination");
        std::fs::create_dir(&destination).unwrap();
        git(&destination, &["init", "--quiet"]);
        git(&destination, &["config", "user.name", "Operator Person"]);
        git(
            &destination,
            &["config", "user.email", "operator@example.test"],
        );
        std::fs::write(workspace.join("file.txt"), "agent change\n").unwrap();
        let running = committed_harvest_running_task(temp.path(), &workspace, None, base);
        let mut plan = AgentTaskPlan::new("identity-plan", vec![running.request.clone()]);
        plan.metadata = serde_json::json!({"cook_goal": "# Fix the widget sizing\n\nDetails..."});
        crate::agent_task_service::record_cook_candidate_commit(
            &mut plan,
            &destination,
            Some(""),
            None,
        );
        // The request crosses to the runner as JSON.
        let carried: AgentTaskRequest =
            serde_json::from_value(serde_json::to_value(&plan.tasks[0]).unwrap()).unwrap();
        let mut running = running;
        running.request = carried;

        let candidate = harvested_candidate(&running).expect("candidate");

        assert_eq!(
            git(
                &workspace,
                &[
                    "show",
                    "-s",
                    "--format=%an <%ae>|%cn <%ce>|%B",
                    &candidate.candidate_sha
                ]
            ),
            "Operator Person <operator@example.test>|Operator Person <operator@example.test>|Fix the widget sizing"
        );
    }

    /// #19717: the candidate takes publication's subject, the agent's
    /// conventional review-form title, not the tracker/goal title; a title
    /// the policy refuses leaves the recorded subject in place.
    #[test]
    fn candidate_commit_subject_is_the_agents_conventional_review_form_title() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (workspace, base) = candidate_attempt_repo(temp.path());
        std::fs::write(workspace.join("file.txt"), "agent change\n").unwrap();
        let mut running = committed_harvest_running_task(temp.path(), &workspace, None, base);
        let mut plan = AgentTaskPlan::new("title-plan", vec![running.request.clone()]);
        plan.metadata = serde_json::json!({"cook_goal": "# Cook candidates use the tracker title"});
        crate::agent_task_service::record_cook_candidate_commit(&mut plan, &workspace, None, None);
        running.request = plan.tasks[0].clone();
        let subject = |title: &str| {
            let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
            outcome.status = AgentTaskOutcomeStatus::Succeeded;
            outcome.outputs =
                serde_json::json!({"review_form": {"pr_title": title, "summary": "s"}});
            harvest_candidate_commit(&mut outcome, &running).expect("harvest");
            let sha = outcome.candidate.expect("candidate").candidate_sha;
            git(&workspace, &["show", "-s", "--format=%B", &sha])
        };

        assert_eq!(
            subject("fix(cook): title candidates like publication"),
            "fix(cook): title candidates like publication"
        );
        assert_eq!(
            subject("Title candidates like publication"),
            "Cook candidates use the tracker title"
        );
    }

    #[test]
    fn timed_out_runner_harvest_bundles_dirty_candidate_for_a_base_only_controller() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (workspace, base) = candidate_attempt_repo(temp.path());
        let controller = temp.path().join("controller");
        git(
            temp.path(),
            &["clone", "-q", workspace.to_str().unwrap(), "controller"],
        );
        std::fs::write(workspace.join("file.txt"), "agent change\n").expect("dirty");
        std::fs::write(workspace.join("new.txt"), "untracked\n").expect("untracked");
        let running = committed_harvest_running_task(temp.path(), &workspace, None, base);
        let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());

        outcome.status = AgentTaskOutcomeStatus::Timeout;
        outcome.failure_classification =
            Some(crate::agent_task::AgentTaskFailureClassification::Timeout);
        harvest_candidate_commit_with_bundle(&mut outcome, &running, true).expect("harvest");
        assert_eq!(outcome.status, AgentTaskOutcomeStatus::Timeout);

        let candidate = outcome.candidate.clone().expect("dirty attempt candidate");
        let bundle = outcome
            .artifacts
            .iter()
            .find(|artifact| {
                artifact.kind == crate::agent_task_promotion::CANDIDATE_BUNDLE_ARTIFACT_KIND
            })
            .expect("runner harvest returns the candidate bundle artifact");
        let path = Path::new(bundle.path.as_deref().expect("bundle path"));
        let bytes = std::fs::read(path).expect("bundle bytes");
        assert_eq!(bundle.size_bytes, Some(bytes.len() as u64));
        assert_eq!(
            bundle.sha256.as_deref(),
            Some(patch_sha256(&bytes).as_str())
        );
        let local_ref = crate::agent_task_promotion::fetch_candidate_bundle(
            &controller,
            path,
            "reaped-harvest-test",
            &candidate,
        )
        .expect("base-only controller fetches the candidate");
        assert_eq!(
            git(&controller, &["rev-parse", &local_ref]),
            candidate.candidate_sha
        );
        let tree = git(
            &controller,
            &["rev-parse", &format!("{local_ref}^{{tree}}")],
        );
        assert_eq!(tree, candidate.tree_sha);
        crate::agent_task_promotion::materialize_candidate_tree(&controller, &candidate)
            .expect("materialize");
        git(&controller, &["add", "--all"]);
        assert_eq!(git(&controller, &["write-tree"]), candidate.tree_sha);
        assert_eq!(git(&controller, &["rev-parse", "HEAD"]), candidate.base_sha);
    }

    #[test]
    fn harvesting_the_same_state_twice_yields_the_same_candidate_sha() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (workspace, base) = candidate_attempt_repo(temp.path());
        std::fs::write(workspace.join("new.txt"), "untracked\n").expect("untracked");
        let running = committed_harvest_running_task(temp.path(), &workspace, None, base);

        let first = harvested_candidate(&running).expect("first harvest");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let second = harvested_candidate(&running).expect("second harvest");

        assert_eq!(first, second);
    }

    #[test]
    fn unchanged_attempt_has_no_candidate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (workspace, base) = candidate_attempt_repo(temp.path());
        std::fs::write(workspace.join("ignored.txt"), "ignored\n").expect("ignored");
        let running = committed_harvest_running_task(temp.path(), &workspace, None, base);
        let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
        outcome.candidate = Some(crate::agent_task::AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: "provider".to_string(),
            candidate_sha: "asserted".to_string(),
            tree_sha: "candidate".to_string(),
        });

        harvest_candidate_commit(&mut outcome, &running).expect("harvest");

        assert_eq!(outcome.candidate, None);
        assert!(git(&workspace, &["for-each-ref", "refs/homeboy/candidates"]).is_empty());
    }

    #[test]
    fn committed_harvest_falls_back_to_source_when_attempt_scratch_is_reaped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (source, base) = candidate_attempt_repo(temp.path());
        std::fs::write(source.join("file.txt"), "agent change\n").expect("agent edit");
        git(&source, &["commit", "--quiet", "-am", "agent change"]);
        let source_head = git(&source, &["rev-parse", "HEAD"]);
        // Uncommitted source state is the operator's, never the candidate's.
        std::fs::write(source.join("operator.txt"), "operator\n").expect("operator dirt");
        let reaped_scratch = temp.path().join("reaped-attempt-workspace");
        assert!(!reaped_scratch.exists());
        let running = committed_harvest_running_task(
            temp.path(),
            &reaped_scratch,
            Some(&source),
            base.clone(),
        );

        let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
        outcome.status = AgentTaskOutcomeStatus::Succeeded;
        harvest_candidate_commit(&mut outcome, &running).expect("harvest falls back to source");

        let candidate = outcome
            .candidate
            .clone()
            .expect("source commit is the candidate");
        assert_eq!(candidate.base_sha, base);
        assert_eq!(candidate.candidate_sha, source_head);
        assert_eq!(
            candidate.tree_sha,
            git(&source, &["rev-parse", &format!("{source_head}^{{tree}}")])
        );
        assert_eq!(
            git(
                &source,
                &["rev-parse", "refs/homeboy/candidates/reaped-harvest-test"]
            ),
            source_head
        );
        assert!(git(
            &source,
            &["ls-tree", "--name-only", &candidate.candidate_sha]
        )
        .lines()
        .all(|name| name != "operator.txt"));
        assert_eq!(
            outcome.metadata["candidate_harvest_root"]["kind"],
            "source_workspace"
        );
        assert_candidate_patch(&outcome, &source);
        let patch = std::fs::read_to_string(outcome.artifacts[0].path.as_ref().unwrap()).unwrap();
        assert!(
            !patch.contains("operator.txt"),
            "exclude later operator edits"
        );
    }

    #[test]
    fn reaped_attempt_with_no_source_commits_has_no_candidate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (source, base) = candidate_attempt_repo(temp.path());
        let not_a_repo = temp.path().join("plain-dir");
        std::fs::create_dir(&not_a_repo).expect("plain dir");
        let running = committed_harvest_running_task(temp.path(), &not_a_repo, Some(&source), base);

        let mut outcome = committed_harvest_preflight_outcome(running.task_id.clone());
        outcome.status = AgentTaskOutcomeStatus::Succeeded;
        harvest_candidate_commit(&mut outcome, &running).expect("harvest");

        assert_eq!(outcome.candidate, None);
        assert!(git(&source, &["for-each-ref", "refs/homeboy/candidates"]).is_empty());
    }
}
