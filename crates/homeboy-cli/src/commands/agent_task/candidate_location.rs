//! Which repository holds a Cook's candidate commit (#18856).
//!
//! `candidate_ref` and `candidate_sha` are only actionable when the operator
//! knows the git directory that contains them. Status, diagnose and the stable
//! summary resolve that location from the Cook's own durable records (never
//! the caller's cwd) and prove it with `git cat-file -e` before reporting it.

use std::path::{Path, PathBuf};

use homeboy::agents::agent_task_lifecycle::AgentTaskRunRecord;
use homeboy::core::error::posix_quote_arg;
use serde_json::{json, Value};

/// One place the Cook's durable records say its candidate may live.
struct CandidateRepoProbe {
    source: &'static str,
    path: PathBuf,
}

/// The candidate commit the record names: the harvested commit first, then
/// the promotion report's candidate.
fn candidate_sha(record: &AgentTaskRunRecord) -> Option<String> {
    record
        .candidate
        .as_ref()
        .map(|candidate| candidate.candidate_sha.clone())
        .or_else(|| {
            promotion(record)
                .and_then(|promotion| promotion.pointer("/candidate/candidate_sha"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|sha| !sha.trim().is_empty())
}

fn promotion(record: &AgentTaskRunRecord) -> Option<&Value> {
    record.cook_delivery().artifacts().promotion.as_ref()
}

/// Ordered by authority: where the ref was pinned, the destination worktree,
/// the recipe's source worktree, the Cook's own destination worktree, the
/// recorded source checkout (and the main worktree sharing its object store),
/// then the registered component.
fn probes(
    record: &AgentTaskRunRecord,
    recipe_source: Option<&str>,
    cook_worktree: Option<&str>,
) -> Vec<CandidateRepoProbe> {
    let mut probes = Vec::new();
    let mut push = |source: &'static str, path: Option<&str>| {
        if let Some(path) = path.filter(|path| !path.trim().is_empty()) {
            probes.push(CandidateRepoProbe {
                source,
                path: PathBuf::from(path),
            });
        }
    };
    let promotion = promotion(record);
    push(
        "promotion_candidate_repo_path",
        promotion
            .and_then(|promotion| promotion.get("candidate_repo_path"))
            .and_then(Value::as_str),
    );
    push(
        "promotion_target",
        promotion
            .and_then(|promotion| promotion.pointer("/target/path"))
            .and_then(Value::as_str),
    );
    push("recipe_source_worktree", recipe_source);
    push("cook_worktree", cook_worktree);
    push(
        "source_checkout",
        record
            .materialization()
            .source_checkout
            .as_ref()
            .and_then(|checkout| checkout.local_path()),
    );
    if let Some(component) = record
        .repository_component()
        .and_then(|bound| homeboy::core::component::load(&bound.component_id).ok())
    {
        probes.push(CandidateRepoProbe {
            source: "registered_component",
            path: PathBuf::from(component.local_path),
        });
    }
    probes
}

fn holds_commit(path: &Path, sha: &str) -> bool {
    path.is_dir()
        && homeboy_core::git::output_allow_empty(
            path,
            &["cat-file", "-e", &format!("{sha}^{{commit}}")],
        )
        .is_some()
}

/// The worktree root for `path`, so the reported location is a directory an
/// operator can `git -C` into from any cwd.
fn worktree_root(path: &Path) -> PathBuf {
    homeboy_core::git::output_allow_empty(path, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .or_else(|| path.canonicalize().ok())
        .unwrap_or_else(|| path.to_path_buf())
}

/// Resolve the candidate location from the record and the recipe's optional
/// source and destination worktrees. Returns `None` when the record names no candidate commit.
pub(crate) fn candidate_location_from(
    record: &AgentTaskRunRecord,
    recipe_source: Option<&str>,
    cook_worktree: Option<&str>,
) -> Option<Value> {
    let sha = candidate_sha(record)?;
    let reference = promotion(record)
        .and_then(|promotion| promotion.get("candidate_ref"))
        .and_then(Value::as_str);
    let probes = probes(record, recipe_source, cook_worktree);
    let recorded = probes.first().map(|probe| worktree_root(&probe.path));
    let Some(found) = probes.iter().find(|probe| holds_commit(&probe.path, &sha)) else {
        return Some(json!({
            "candidate_repo_path": Value::Null,
            "candidate_sha": sha,
            "candidate_repo_unavailable": {
                "reason": "no repository recorded for this Cook contains the candidate commit",
                "tried": probes
                    .iter()
                    .map(|probe| json!({"source": probe.source, "path": probe.path}))
                    .collect::<Vec<_>>(),
            },
        }));
    };
    let root = worktree_root(&found.path);
    let display = root.to_string_lossy().into_owned();
    let ref_resolves = reference.is_some_and(|reference| {
        homeboy_core::git::output_allow_empty(
            &root,
            &["rev-parse", "--verify", "--quiet", reference],
        )
        .is_some()
    });
    let mut location = json!({
        "candidate_repo_path": display,
        "candidate_repo_source": found.source,
        "candidate_inspect_command": format!(
            "git -C {} show {}",
            posix_quote_arg(&display),
            posix_quote_arg(&sha)
        ),
    });
    if let Some(reference) = reference {
        location["candidate_ref_resolves"] = json!(ref_resolves);
        if ref_resolves {
            location["candidate_ref_inspect_command"] = json!(format!(
                "git -C {} show {}",
                posix_quote_arg(&display),
                posix_quote_arg(reference)
            ));
        }
    }
    if let Ok(git_dir) = homeboy_core::git::git_common_dir(&root, None) {
        location["candidate_git_common_dir"] = json!(git_dir);
    }
    if recorded.as_ref().is_some_and(|recorded| recorded != &root) {
        location["candidate_repo_note"] = json!(
            "The candidate was not found where the Cook recorded its destination; this location was resolved from the Cook's other recorded checkouts."
        );
    }
    Some(location)
}

/// Resolve the candidate location for a record, reading the recipe's source
/// and destination worktrees when they exist.
pub(crate) fn candidate_location(record: &AgentTaskRunRecord) -> Option<Value> {
    candidate_sha(record)?;
    let recipe =
        homeboy::agents::agent_task_service::load_recipe_for_attempt(&record.run_id, Some(record))
            .unwrap_or(None);
    let recipe_source = recipe
        .as_ref()
        .and_then(|recipe| recipe.finalization["source_worktree_path"].as_str());
    // An attempt that finished but was never promoted records no target; the
    // recipe still names the worktree the Cook was given.
    let cook_worktree = recipe
        .as_ref()
        .and_then(|recipe| recipe.finalization["to_worktree"].as_str())
        .and_then(|destination| {
            if Path::new(destination).is_dir() {
                return Some(destination.to_string());
            }
            homeboy::core::worktree_provider::resolve_native_worktree_mutation_target(destination)
                .ok()
                .flatten()
                .map(|worktree| worktree.path.display().to_string())
        });
    candidate_location_from(record, recipe_source, cook_worktree.as_deref())
}

/// Copy the resolved location fields onto a status or diagnose payload.
pub(crate) fn attach_candidate_location(value: &mut Value, record: &AgentTaskRunRecord) {
    let Some(Value::Object(location)) = candidate_location(record) else {
        return;
    };
    for (key, field) in location {
        if key == "candidate_sha" && !value["candidate_sha"].is_null() {
            continue;
        }
        value[key] = field;
    }
}

/// Promotion records gate/materialization evidence, not current branch reachability.
pub(crate) fn attach_candidate_branch_status(
    value: &mut Value,
    record: Option<&AgentTaskRunRecord>,
) {
    let was_applied = value["candidate"]["state"] == "applied";
    if was_applied {
        value["candidate"]["state"] = json!("placement_unverified");
    }
    let Some(record) = record else { return };
    if let Some(receipt) = &record.cook_delivery().artifacts().local_delivery {
        value["local_delivery"] = receipt.clone();
    }
    let Ok(Some(report)) =
        homeboy::agents::agent_task_service::recorded_promotion_report(record.cook_delivery())
    else {
        return;
    };
    let (Some(path), Some(branch), Some(sha)) = (
        report.pointer("/target/path").and_then(Value::as_str),
        report.pointer("/target/branch").and_then(Value::as_str),
        report
            .pointer("/candidate/candidate_sha")
            .and_then(Value::as_str),
    ) else {
        return;
    };
    let reference = report["candidate_ref"].as_str();
    let pinned = report["publication_sha"].as_str().unwrap_or(sha);
    let full_branch = format!("refs/heads/{branch}");
    let repo = report["candidate_repo_path"].as_str().unwrap_or(path);
    let (branch_repo, checkout) = match branch_checkout(Path::new(path), &full_branch) {
        Some(checkout) => (path, Some(checkout)),
        None => (repo, branch_checkout(Path::new(repo), &full_branch)),
    };
    let contains = |commit: &str, directory: &str, descendant: &str| {
        homeboy_core::git::is_ancestor(directory, commit, descendant).unwrap_or(false)
    };
    if [sha, pinned].into_iter().any(|commit| {
        contains(commit, branch_repo, &full_branch)
            && checkout
                .as_deref()
                .is_some_and(|checkout| checkout.is_empty() || contains(commit, checkout, "HEAD"))
    }) {
        if was_applied || report["status"] == "applied" {
            value["candidate"]["state"] = json!("applied");
        }
        return;
    }
    let Some(reference) = reference else { return };
    if !reference.starts_with("refs/homeboy/candidates/")
        || homeboy_core::git::output_allow_empty(
            Path::new(repo),
            &["rev-parse", "--verify", "--quiet", reference],
        )
        .as_deref()
            != Some(pinned)
    {
        return;
    }
    let cook = record.cook_id().unwrap_or(&record.run_id);
    let apply = match checkout.as_deref() {
        Some("") if holds_commit(Path::new(repo), &full_branch) => {
            let operation = apply_operation(repo, &full_branch, pinned);
            let git = format!("git -C {}", posix_quote_arg(repo));
            format!(
                "{git} switch -- {} && {git} {operation} {}",
                posix_quote_arg(branch),
                posix_quote_arg(pinned)
            )
        }
        Some(checkout) if holds_commit(Path::new(checkout), pinned) => {
            let operation = apply_operation(checkout, "HEAD", pinned);
            format!(
                "git -C {} {operation} {}",
                posix_quote_arg(checkout),
                posix_quote_arg(pinned)
            )
        }
        _ => format!("homeboy agent-task recover {}", posix_quote_arg(cook)),
    };
    if was_applied || report["status"] == "applied" {
        value["candidate"]["state"] = json!("detached_ref");
    }
    value["candidate_branch_status"] = json!({
        "branch": branch, "reference": reference, "sha": pinned, "apply_command": apply,
    });
}

fn apply_operation(repo: &str, tip: &str, sha: &str) -> &'static str {
    if homeboy_core::git::is_ancestor(repo, tip, sha).unwrap_or(false) {
        "merge --ff-only --no-overwrite-ignore"
    } else if holds_commit(Path::new(repo), &format!("{sha}^2")) {
        "cherry-pick -m 1"
    } else {
        "cherry-pick"
    }
}

/// `Some("")` means the branch is not checked out; `None` means Git could
/// not establish the checkout state.
fn branch_checkout(path: &Path, branch: &str) -> Option<String> {
    let listing =
        homeboy_core::git::output_allow_empty(path, &["worktree", "list", "--porcelain", "-z"])?;
    let mut path = "";
    for field in listing.split('\0') {
        if let Some(worktree) = field.strip_prefix("worktree ") {
            path = worktree;
        } else if field.strip_prefix("branch ") == Some(branch) {
            return Some(path.to_string());
        }
    }
    Some(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::agent_task::tests::support::with_isolated_home;

    fn repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        homeboy_test_support::git::output(path, &["init", "-q"]);
        homeboy_test_support::git::output(path, &["config", "user.email", "t@example.com"]);
        homeboy_test_support::git::output(path, &["config", "user.name", "t"]);
        homeboy_test_support::git::output(path, &["commit", "-q", "--allow-empty", "-m", "base"]);
    }

    /// A real durable lifecycle record, so the projection reads exactly what
    /// status reads.
    fn record_with(mut metadata: Value) -> AgentTaskRunRecord {
        let checkout = metadata["source_checkout"].take();
        let delivery = metadata["cook_delivery"].take();
        let run_id = "cook-attempt-1-a";
        let plan = crate::commands::agent_task::tests::support::test_plan();
        homeboy::agents::agent_task_lifecycle::submit_plan(&plan, Some(run_id)).unwrap();
        homeboy::agents::agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            *record.metadata_for_test() = metadata.clone();
            record.materialization_for_test().source_checkout = checkout.as_str().map(|path| {
                homeboy::agents::agent_task_lifecycle::SourceCheckout::at_path_for_test(path)
            });
            if !delivery.is_null() {
                record.set_cook_delivery_for_test(delivery.clone());
            }
            record.set_cook_id_for_test("cook");
        })
        .unwrap()
    }

    #[test]
    fn candidate_repo_path_resolves_source_checkout_independent_of_cwd() {
        with_isolated_home(|home| {
            // An unrelated checkout recorded as the destination lacks the object.
            let unrelated = home.path().join("unrelated-issue-worktree");
            repo(&unrelated);
            // The Cook's own source checkout holds the candidate commit.
            let source = home.path().join("cook-source");
            repo(&source);
            std::fs::write(source.join("change.txt"), "candidate").unwrap();
            homeboy_test_support::git::output(&source, &["add", "change.txt"]);
            homeboy_test_support::git::output(&source, &["commit", "-q", "-m", "candidate"]);
            let sha = homeboy_test_support::git::output(&source, &["rev-parse", "HEAD"]);
            // The caller's cwd is a third repository that knows nothing of it.
            let caller = home.path().join("caller-cwd");
            repo(&caller);
            assert!(homeboy_test_support::git::GitFixture::new(&caller)
                .try_execute(&["cat-file", "-e", &sha])
                .map(|output| output.status)
                .unwrap()
                .code()
                .is_some_and(|code| code != 0));

            let record = record_with(json!({
                "source_checkout": source,
                "cook_delivery": {"artifacts": {"promotion": {
                    "target": {"path": unrelated},
                    "candidate_ref": "refs/homeboy/candidates/cook",
                    "candidate": {"candidate_sha": sha},
                }}},
            }));
            let location = candidate_location_from(&record, None, None).unwrap();
            let path = location["candidate_repo_path"].as_str().unwrap();
            assert_eq!(
                Path::new(path).canonicalize().unwrap(),
                source.canonicalize().unwrap()
            );
            assert_eq!(location["candidate_repo_source"], "source_checkout");
            assert!(location["candidate_repo_note"].is_string());
            assert_eq!(location["candidate_ref_resolves"], false);
            // The reported path proves the object from the caller's cwd.
            assert!(homeboy_test_support::git::GitFixture::new(&caller)
                .try_execute(&["-C", path, "cat-file", "-e", &sha])
                .map(|output| output.status)
                .unwrap()
                .success());
            assert!(location["candidate_inspect_command"]
                .as_str()
                .unwrap()
                .starts_with("git -C "));
        });
    }

    #[test]
    fn candidate_repo_path_prefers_pinned_destination_with_ref() {
        with_isolated_home(|home| {
            let destination = home.path().join("destination");
            repo(&destination);
            let sha = homeboy_test_support::git::output(&destination, &["rev-parse", "HEAD"]);
            homeboy_test_support::git::output(
                &destination,
                &["update-ref", "refs/homeboy/candidates/cook", &sha],
            );
            let record = record_with(json!({
                "cook_delivery": {"artifacts": {"promotion": {
                    "target": {"path": destination},
                    "candidate_ref": "refs/homeboy/candidates/cook",
                    "candidate": {"candidate_sha": sha},
                }}},
            }));
            let location = candidate_location_from(&record, None, None).unwrap();
            assert_eq!(location["candidate_repo_source"], "promotion_target");
            assert_eq!(location["candidate_ref_resolves"], true);
            assert!(location.get("candidate_repo_note").is_none());
            assert!(location["candidate_ref_inspect_command"].is_string());
        });
    }

    /// #21056: an attempt that finished but was never promoted records no
    /// target; its candidate is in the worktree the recipe gave the Cook.
    #[test]
    fn unpromoted_candidate_is_found_in_the_cooks_own_worktree() {
        with_isolated_home(|home| {
            use homeboy::agents::agent_task_service::{
                persist_initial_recipe, CookFinalization, CookIdentity, CookProviderTransport,
                CookRequest, CookRetryPolicy, CookWorkspace,
            };
            let worktree = home.path().join("cook-worktree");
            repo(&worktree);
            let sha = homeboy_test_support::git::output(&worktree, &["rev-parse", "HEAD"]);
            let mut record = record_with(json!({}));
            persist_initial_recipe(&CookRequest {
                identity: CookIdentity {
                    cook_id: "cook".into(),
                    initial_run_id: record.run_id.clone(),
                    initial_plan: crate::commands::agent_task::tests::support::test_plan(),
                },
                workspace: CookWorkspace {
                    to_worktree: worktree.display().to_string(),
                    source_worktree_path: None,
                    task_base_sha: None,
                    source_refs: vec![],
                },
                provider_transport: CookProviderTransport {
                    provider_invocation: None,
                    attempt_dispatcher: None,
                },
                gates: Default::default(),
                retry_policy: CookRetryPolicy { max_attempts: 1 },
                finalization: CookFinalization {
                    publish_mode: Default::default(),
                    publish_incomplete_draft: false,
                    no_finalize: true,
                    draft_pr: false,
                    base: "main".into(),
                    head: None,
                    title: "fix: candidate".into(),
                    commit_message: "fix: candidate".into(),
                    protected_branches: vec![],
                },
                harvest_context: Default::default(),
            })
            .unwrap();
            record.candidate = Some(
                serde_json::from_value(json!({
                    "base_sha": sha, "candidate_sha": sha, "tree_sha": sha,
                }))
                .unwrap(),
            );
            let location = candidate_location(&record).unwrap();
            assert_eq!(location["candidate_repo_source"], "cook_worktree");
            assert_eq!(
                Path::new(location["candidate_repo_path"].as_str().unwrap())
                    .canonicalize()
                    .unwrap(),
                worktree.canonicalize().unwrap()
            );
        });
    }

    #[test]
    fn missing_candidate_object_reports_tried_paths() {
        with_isolated_home(|home| {
            let destination = home.path().join("destination");
            repo(&destination);
            let record = record_with(json!({
                "cook_delivery": {"artifacts": {"promotion": {
                    "target": {"path": destination},
                    "candidate": {"candidate_sha": "0123456789abcdef0123456789abcdef01234567"},
                }}},
            }));
            let location = candidate_location_from(&record, None, None).unwrap();
            assert!(location["candidate_repo_path"].is_null());
            assert_eq!(
                location["candidate_repo_unavailable"]["tried"][0]["source"],
                "promotion_target"
            );
        });
    }
}
