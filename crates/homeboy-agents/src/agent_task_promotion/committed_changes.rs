use std::path::Path;

use serde_json::{json, Value};

use homeboy_core::{Error, Result};

use super::types::AgentTaskPromotionRequest;

pub(crate) struct AdoptionAdmission {
    pub(crate) base_ref: String,
    pub(crate) candidate: String,
    pub(crate) historical_task_base: Option<String>,
    pub(crate) adoption_merge: Option<AdoptionMergeProof>,
    pub(crate) tree_sha: String,
    pub(crate) commit_range: String,
    pub(crate) commits: Vec<Value>,
}

/// The graph roles authenticated when adoption selects a merge commit. Keeping
/// these immutable IDs in promotion evidence makes the candidate-only delta
/// independently reviewable without relying on branch names or mutable refs.
#[derive(Clone)]
pub(crate) struct AdoptionMergeProof {
    pub(crate) candidate_parent: String,
    pub(crate) resolved_base_parent: String,
    pub(crate) candidate_tree: String,
    pub(crate) resolved_base_tree: String,
}

/// `harvested_base` is the base recorded with a candidate Homeboy itself
/// harvested: the whole delta since it is the candidate, however many commits
/// or merged parents that took.
pub(crate) fn adopted_commit(
    options: &AgentTaskPromotionRequest,
    harvested_base: Option<&str>,
) -> Result<Option<AdoptionAdmission>> {
    let Some(worktree_path) = options.source_worktree_path.as_deref() else {
        return Ok(None);
    };
    if !worktree_path.is_dir() {
        return Ok(None);
    }
    let candidate = resolve_candidate(worktree_path, options.candidate_ref.as_deref())?;
    let mut fast_forward = false;
    if options.candidate_ref.is_some() {
        let recovered = recover_candidate_destination(
            worktree_path,
            &candidate,
            options.task_base_sha.as_deref(),
            options.dry_run,
        )?;
        if !recovered {
            ensure_clean_source(worktree_path, &candidate)?;
            fast_forward = fast_forward_clean_base(
                worktree_path,
                &candidate,
                options.task_base_sha.as_deref(),
                options.dry_run,
            )?;
        }
    }
    if options.candidate_ref.is_some() {
        let head = homeboy_core::git::run_git(
            worktree_path,
            &["rev-parse", "--verify", "HEAD^{commit}"],
            "inspect candidate commits",
        )?;
        if candidate != head.trim()
            && !(options.dry_run
                && (fast_forward
                    || recover_candidate_destination(
                        worktree_path,
                        &candidate,
                        options.task_base_sha.as_deref(),
                        true,
                    )?))
        {
            return Err(Error::validation_invalid_argument(
                "candidate_ref",
                "candidate revision must equal the recorded source worktree HEAD",
                Some(candidate),
                None,
            ));
        }
    }

    let (base_ref, historical_task_base, adoption_merge) = if let Some(base) = harvested_base {
        (base.to_string(), Some(base.to_string()), None)
    } else if options.candidate_ref.is_some() {
        resolve_adoption_candidate_base(
            worktree_path,
            &candidate,
            options.task_base_sha.as_deref(),
            options.base_ref.as_deref(),
        )?
    } else {
        let Some(base_ref) = resolve_committed_changes_base(
            worktree_path,
            options.task_base_sha.as_deref(),
            options.base_ref.as_deref(),
        )?
        else {
            return Ok(None);
        };
        (base_ref, None, None)
    };
    let is_ancestor = homeboy_core::git::run_git_output(
        worktree_path,
        &["merge-base", "--is-ancestor", &base_ref, &candidate],
        "inspect commit ancestry",
    )
    .map(|output| output.status)
    .map_err(|error| Error::git_command_failed(error.to_string()))?
    .success();
    if !is_ancestor {
        return Err(Error::validation_invalid_argument(
            "candidate_ref",
            "candidate revision is not descended from the recorded task base",
            Some(candidate),
            None,
        ));
    }
    let changed_files = git_lines(
        worktree_path,
        &["diff", "--name-only", &base_ref, &candidate],
    )?;
    if changed_files.is_empty() {
        return Ok(None);
    }
    let tree_sha = homeboy_core::git::run_git(
        worktree_path,
        &["rev-parse", &format!("{candidate}^{{tree}}")],
        "inspect candidate commits",
    )?
    .trim()
    .to_string();
    let commit_range = format!("{base_ref}..{candidate}");
    let commits = committed_change_evidence(worktree_path, &commit_range)?;
    if commits.is_empty() {
        return Ok(None);
    }
    Ok(Some(AdoptionAdmission {
        base_ref,
        candidate,
        historical_task_base,
        adoption_merge,
        tree_sha,
        commit_range,
        commits,
    }))
}

/// Explicit adoption is scoped to the immutable candidate delta, not the task's
/// historical workspace base. A candidate may be a normal one-parent commit or
/// a two-parent merge that incorporates the verified base after it advanced.
fn resolve_adoption_candidate_base(
    cwd: &Path,
    candidate: &str,
    task_base_sha: Option<&str>,
    resolved_base_ref: Option<&str>,
) -> Result<(String, Option<String>, Option<AdoptionMergeProof>)> {
    let parents = homeboy_core::git::run_git(
        cwd,
        &["rev-list", "--parents", "-n", "1", candidate],
        "inspect candidate commits",
    )?;
    let mut identities = parents.split_whitespace();
    let _commit = identities.next();
    let parents = identities.map(str::to_string).collect::<Vec<_>>();
    let historical_task_base = task_base_sha
        .filter(|base| !base.trim().is_empty())
        .map(|base| {
            homeboy_core::git::run_git(
                cwd,
                &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
                "inspect candidate commits",
            )
            .map(|base| base.trim().to_string())
        })
        .transpose()?;
    match parents.as_slice() {
        [parent] => {
            validate_adoption_parent_lineage(
                cwd,
                candidate,
                parent,
                historical_task_base.as_deref(),
            )?;
            Ok((parent.clone(), historical_task_base, None))
        }
        [candidate_parent, resolved_base_parent] => {
            let resolved_base = resolved_base_ref
                .filter(|base| !base.trim().is_empty())
                .map(|base| resolve_adoption_base_ref(cwd, base))
                .transpose()?
                .map(|base| base.trim().to_string())
                .ok_or_else(|| {
                    adoption_graph_error(
                        candidate,
                        "merge candidate requires the resolved immutable base ref",
                    )
                })?;
            if resolved_base != *resolved_base_parent {
                return Err(adoption_graph_error(
                    candidate,
                    "merge candidate's second parent does not equal the resolved immutable base",
                ));
            }
            let historical = historical_task_base.as_deref().ok_or_else(|| {
                adoption_graph_error(
                    candidate,
                    "merge candidate requires the recorded immutable task base",
                )
            })?;
            for (role, revision) in [
                ("candidate-side parent", candidate_parent.as_str()),
                ("resolved base parent", resolved_base_parent.as_str()),
            ] {
                if !is_ancestor(cwd, historical, revision)? {
                    return Err(adoption_graph_error(candidate, &format!(
                        "merge candidate's {role} regresses or is unrelated to the recorded task base"
                    )));
                }
            }
            if is_ancestor(cwd, resolved_base_parent, candidate_parent)?
                || is_ancestor(cwd, candidate_parent, resolved_base_parent)?
            {
                return Err(adoption_graph_error(
                    candidate,
                    "merge parents do not represent distinct candidate and advanced-base lineages",
                ));
            }
            Ok((
                resolved_base_parent.clone(),
                historical_task_base,
                Some(AdoptionMergeProof {
                    candidate_parent: candidate_parent.clone(),
                    resolved_base_parent: resolved_base_parent.clone(),
                    candidate_tree: homeboy_core::git::run_git(
                        cwd,
                        &["rev-parse", &format!("{candidate}^{{tree}}")],
                        "inspect candidate commits",
                    )?
                    .trim()
                    .to_string(),
                    resolved_base_tree: homeboy_core::git::run_git(
                        cwd,
                        &["rev-parse", &format!("{resolved_base_parent}^{{tree}}")],
                        "inspect candidate commits",
                    )?
                    .trim()
                    .to_string(),
                }),
            ))
        }
        _ => Err(adoption_graph_error(
            candidate,
            "adopted candidate must have one parent or exactly two authenticated merge parents",
        )),
    }
}

/// Adoption freshness is resolved from the authoritative remote-tracking ref.
/// A local branch can lag (or point at an operator's unrelated checkout), while
/// the documented recovery merge is made from the exact `origin/<base>` commit.
/// An explicit object id remains authoritative and is never redirected.
fn resolve_adoption_base_ref(cwd: &Path, requested: &str) -> Result<String> {
    let requested = requested.trim();
    let mut candidates = Vec::new();
    if !requested.contains('/') && !is_full_git_object_id(requested) {
        candidates.push(format!("origin/{requested}"));
    }
    candidates.push(requested.to_string());
    candidates
        .into_iter()
        .find_map(|candidate| {
            homeboy_core::git::run_git(
                cwd,
                &["rev-parse", "--verify", &format!("{candidate}^{{commit}}")],
                "inspect candidate commits",
            )
            .ok()
        })
        .map(|base| base.trim().to_string())
        .ok_or_else(|| {
            adoption_graph_error(requested, "resolved immutable base ref is unavailable")
        })
}

fn is_full_git_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_adoption_parent_lineage(
    cwd: &Path,
    candidate: &str,
    parent: &str,
    historical_task_base: Option<&str>,
) -> Result<()> {
    if !is_ancestor(cwd, parent, candidate)? {
        return Err(adoption_graph_error(
            candidate,
            "adopted candidate is not descended from its immutable parent base",
        ));
    }
    if let Some(historical) = historical_task_base.filter(|historical| *historical != candidate) {
        // Either direction is linear provenance. In particular, the recorded
        // task base may have advanced after this candidate was created (its
        // parent is behind task base). Adoption's normal gates re-verify the
        // candidate tree; freshness is not an ancestry admission requirement.
        if !is_ancestor(cwd, historical, parent)? && !is_ancestor(cwd, parent, historical)? {
            let merge_base = homeboy_core::git::run_git_output(
                cwd,
                &["merge-base", historical, parent],
                "inspect commit ancestry",
            )
            .map_err(|error| Error::git_command_failed(error.to_string()))?;
            let relationship = match merge_base.status.code() {
                Some(0) => "diverged",
                Some(1) => "unrelated",
                _ => {
                    return Err(Error::git_command_failed(
                        String::from_utf8_lossy(&merge_base.stderr).to_string(),
                    ));
                }
            };
            return Err(Error::validation_invalid_argument(
                "task_base_sha",
                format!(
                    "adopted candidate parent and recorded task base are {relationship}; refusing ambiguous adoption provenance; rebase the candidate onto the task base: git rebase --onto {historical} {parent} {candidate}"
                ),
                Some(historical.to_string()),
                None,
            ));
        }
    }
    Ok(())
}

fn is_ancestor(cwd: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    homeboy_core::git::run_git_output(
        cwd,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        "inspect commit ancestry",
    )
    .map(|output| output.status)
    .map(|status| status.success())
    .map_err(|error| Error::git_command_failed(error.to_string()))
}

fn adoption_graph_error(candidate: &str, message: &str) -> Error {
    Error::validation_invalid_argument("candidate_ref", message, Some(candidate.to_string()), None)
}

/// Recover only an exact candidate tree on its recorded base. Inspect the live
/// index and worktree separately so unrelated staged or unstaged bytes survive.
pub(crate) fn recover_candidate_destination(
    cwd: &Path,
    candidate: &str,
    base: Option<&str>,
    dry_run: bool,
) -> Result<bool> {
    let head =
        homeboy_core::git::run_git(cwd, &["rev-parse", "HEAD"], "inspect candidate commits")?;
    let tree = homeboy_core::git::run_git(
        cwd,
        &["rev-parse", &format!("{candidate}^{{tree}}")],
        "inspect candidate commits",
    )?;
    let index_tree = homeboy_core::git::run_git(cwd, &["write-tree"], "inspect candidate commits")?;
    if head.trim() != candidate && index_tree.trim() != tree.trim() {
        let Some(base) = base else { return Ok(false) };
        let base = homeboy_core::git::run_git(
            cwd,
            &["rev-parse", &format!("{base}^{{commit}}")],
            "inspect candidate commits",
        )?;
        if head.trim() != base.trim() || !is_ancestor(cwd, head.trim(), candidate)? {
            return Ok(false);
        }
    }
    let head_tree = homeboy_core::git::run_git(
        cwd,
        &["rev-parse", "HEAD^{tree}"],
        "inspect candidate commits",
    )?;
    if index_tree.trim() != tree.trim() && index_tree.trim() != head_tree.trim() {
        return Ok(false);
    }
    let observed = crate::agent_task_candidate_tree::workspace_tree(cwd)?;
    if observed.trim() != tree.trim() {
        return Ok(false);
    }
    if !dry_run {
        // Mixed reset updates HEAD and index, never the authenticated worktree.
        homeboy_core::git::run_git(
            cwd,
            &["reset", "--mixed", candidate],
            "inspect candidate commits",
        )?;
    }
    Ok(true)
}

/// An unpublished Cook's destination is restored to its base (#20458) while the
/// candidate ref keeps the work. Adopting that candidate fast-forwards the clean
/// checkout from exactly its recorded base; any other HEAD is left alone. Git
/// refuses rather than overwrite an ignored file. Returns whether it applies.
fn fast_forward_clean_base(
    cwd: &Path,
    candidate: &str,
    base: Option<&str>,
    dry_run: bool,
) -> Result<bool> {
    let Some(base) = base else { return Ok(false) };
    let head = resolve_candidate_revision(cwd, "HEAD")?;
    if head == candidate
        || head != resolve_candidate_revision(cwd, base)?
        || !is_ancestor(cwd, &head, candidate)?
    {
        return Ok(false);
    }
    if !dry_run {
        homeboy_core::git::run_git(
            cwd,
            &["merge", "--ff-only", "--no-overwrite-ignore", candidate],
            "fast-forward the clean base onto the candidate",
        )?;
    }
    Ok(true)
}

/// A dirty source that recovery could not adopt is refused with the paths
/// whose bytes differ from the candidate tree, so the operator sees exactly
/// what stands between the checkout and the candidate. When the bytes already
/// match, the refusal names the dirty paths instead.
fn ensure_clean_source(cwd: &Path, candidate: &str) -> Result<()> {
    let status = git_lines(cwd, &["status", "--porcelain", "--untracked-files=all"])?;
    if status.is_empty() {
        return Ok(());
    }
    let observed = crate::agent_task_candidate_tree::workspace_tree(cwd)?;
    let differing = git_lines(
        cwd,
        &[
            "diff",
            "--name-only",
            &format!("{candidate}^{{tree}}"),
            &observed,
        ],
    )?;
    let (description, paths) = if differing.is_empty() {
        ("dirty paths", status)
    } else {
        ("paths that differ from the candidate tree", differing)
    };
    let mut error = Error::validation_invalid_argument(
        "source_worktree",
        format!(
            "candidate source worktree is dirty; refusing to derive an ambiguous commit candidate; {description}: {}",
            paths.join(", ")
        ),
        Some(cwd.display().to_string()),
        None,
    );
    error.details["paths"] = json!(paths);
    Err(error)
}

pub(crate) fn resolve_candidate_revision(cwd: &Path, requested: &str) -> Result<String> {
    resolve_candidate(cwd, Some(requested))
}

fn resolve_candidate(cwd: &Path, requested: Option<&str>) -> Result<String> {
    let candidate = requested.unwrap_or("HEAD");
    homeboy_core::git::run_git(
        cwd,
        &["rev-parse", "--verify", &format!("{candidate}^{{commit}}")],
        "inspect candidate commits",
    )
    .map(|value| value.trim().to_string())
    .map_err(|_| {
        Error::validation_invalid_argument(
            "candidate_ref",
            "candidate revision is not present in the recorded source repository",
            Some(candidate.to_string()),
            None,
        )
    })
}

fn resolve_committed_changes_base(
    cwd: &Path,
    task_base_sha: Option<&str>,
    requested: Option<&str>,
) -> Result<Option<String>> {
    if let Some(base) = task_base_sha.filter(|value| !value.trim().is_empty()) {
        let base = homeboy_core::git::run_git(
            cwd,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
            "inspect candidate commits",
        )?;
        let is_ancestor = homeboy_core::git::run_git_output(
            cwd,
            &["merge-base", "--is-ancestor", base.trim(), "HEAD"],
            "inspect commit ancestry",
        )
        .map(|output| output.status)
        .map_err(|error| Error::git_command_failed(error.to_string()))?
        .success();
        if !is_ancestor {
            return Err(Error::validation_invalid_argument(
                "task_base_sha",
                "recorded task base is not an ancestor of the source workspace HEAD; refusing to promote unrelated or pre-existing commits",
                Some(base.trim().to_string()),
                None,
            ));
        }
        return Ok(Some(base.trim().to_string()));
    }
    let mut candidates = Vec::new();
    if let Some(requested) = requested.filter(|value| !value.trim().is_empty()) {
        candidates.push(requested.to_string());
        if !requested.contains('/') {
            candidates.push(format!("origin/{requested}"));
        }
    }
    candidates.push("@{upstream}".to_string());
    for candidate in candidates {
        if homeboy_core::git::run_git(
            cwd,
            &["rev-parse", "--verify", &format!("{candidate}^{{commit}}")],
            "inspect candidate commits",
        )
        .is_ok()
        {
            let merge_base = homeboy_core::git::run_git(
                cwd,
                &["merge-base", &candidate, "HEAD"],
                "inspect candidate commits",
            )?;
            return Ok(Some(merge_base.trim().to_string()));
        }
    }
    Ok(None)
}

fn committed_change_evidence(cwd: &Path, range: &str) -> Result<Vec<Value>> {
    let output = homeboy_core::git::run_git(
        cwd,
        &["log", "--reverse", "--format=%H%x1f%an%x1f%ae%x1f%s", range],
        "inspect candidate commits",
    )?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\u{1f}');
            Some(json!({
                "sha": fields.next()?,
                "author_name": fields.next()?,
                "author_email": fields.next()?,
                "subject": fields.next()?,
            }))
        })
        .collect())
}

fn git_lines(cwd: &Path, args: &[&str]) -> Result<Vec<String>> {
    Ok(
        homeboy_core::git::run_git(cwd, args, "inspect candidate commits")?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
    )
}
