//! Release several components of one repository with one update of its default
//! branch (#20998).
//!
//! Every component is first released locally on its own, so one that fails is
//! rolled back alone. The surviving releases are then folded into one commit
//! that carries every tag, and the branch and tags go out in one atomic push.
//! Every push to the branch starts its own CI run, so a release run starts one
//! instead of one per component. Work that needs the pushed tag (package, GitHub
//! Release, publish) stays with `homeboy release <component> --head`, one
//! component at a time.

use std::path::Path;

use homeboy_core::component::{self, Component};
use homeboy_core::error::{Error, Result};
use homeboy_core::git::{self, CombinedRelease};

use super::types::{
    BatchReleaseComponentResult, BatchReleaseResult, ReleaseCommandInput, ReleaseCommandResult,
};
use super::workflow::{run_command, summarize_batch, PUSHED_STATUS};

/// How often the release commit is recreated because the branch moved.
const MAX_PUSH_ATTEMPTS: usize = 5;

/// The checkout every component of the run shares.
struct Checkout {
    root: String,
    remote: String,
    branch: String,
}

/// Prepare every target locally, then push one release commit with all tags.
///
/// A target is a component ID or a component directory. Results keep the order
/// of `targets`. A component whose preparation fails leaves no change or tag
/// and does not stop the others. A single surviving component keeps its own
/// release commit. An `Err` means nothing was prepared or pushed.
pub fn run_single_push(
    targets: &[String],
    input_template: &ReleaseCommandInput,
) -> Result<BatchReleaseResult> {
    let resolved: Vec<(String, Result<Component>)> = targets
        .iter()
        .map(|target| {
            (
                target.clone(),
                component::resolve_effective(Some(target), None, None),
            )
        })
        .collect();
    let mut input_template = input_template.clone();
    input_template.pipeline.prepare_only = true;
    if input_template.dry_run {
        return Ok(summarize_batch(prepare_all(&resolved, &input_template)));
    }

    let checkout = Checkout::shared_by(resolved.iter().filter_map(|(_, c)| c.as_ref().ok()))?;
    let original_head = git::get_head_commit(&checkout.root)?;
    let mut base = checkout.sync()?;
    for attempt in 1..=MAX_PUSH_ATTEMPTS {
        let mut results = prepare_all(&resolved, &input_template);
        let releases: Vec<CombinedRelease> = results.iter().filter_map(prepared).collect();
        if releases.is_empty() {
            return Ok(summarize_batch(results));
        }
        let tags: Vec<String> = releases.iter().map(|r| r.tag.clone()).collect();

        let pushed = checkout
            .combine(&releases, &base)
            .and_then(|()| checkout.push(&tags));
        let push_error = match pushed {
            Ok(()) => {
                let commit = git::get_head_commit(&checkout.root)?;
                homeboy_core::log_status!(
                    "release",
                    "Pushed {} release(s) to {} in one update: {}",
                    tags.len(),
                    checkout.branch,
                    tags.join(", ")
                );
                for result in &mut results {
                    mark_pushed(result, &commit);
                }
                return Ok(summarize_batch(results));
            }
            Err(error) => error,
        };

        // Only a branch that moved is worth another attempt. Any other
        // rejection (credentials, branch rules) would repeat unchanged.
        let tip = checkout.fetch_tip();
        checkout.discard(&tags, &base)?;
        let moved = matches!(&tip, Ok(tip) if *tip != base);
        if !moved || attempt == MAX_PUSH_ATTEMPTS {
            checkout.reset_to(&original_head)?;
            let reason = format!(
                "The release commit and tags were not pushed to {} after {attempt} attempt(s): {push_error}",
                checkout.branch
            );
            for result in &mut results {
                mark_push_failed(result, &reason);
            }
            return Ok(summarize_batch(results));
        }
        base = checkout.sync()?;
        homeboy_core::log_status!(
            "release",
            "{} moved to {} before the push; recreating the release commit there",
            checkout.branch,
            base
        );
    }
    unreachable!("the last push attempt returns")
}

fn prepare_all(
    targets: &[(String, Result<Component>)],
    input_template: &ReleaseCommandInput,
) -> Vec<BatchReleaseComponentResult> {
    targets
        .iter()
        .map(|(target, component)| {
            let component = match component {
                Ok(component) => component,
                Err(error) => return failed(target, error.to_string()),
            };
            homeboy_core::log_status!("release", "--- Preparing '{}' ---", component.id);
            match run_command(ReleaseCommandInput {
                component_id: component.id.clone(),
                path_override: Some(component.local_path.clone()),
                ..input_template.clone()
            }) {
                Ok((result, _)) => BatchReleaseComponentResult {
                    component_id: component.id.clone(),
                    status: result.status.clone(),
                    error: None,
                    result: Some(result),
                },
                Err(error) => {
                    homeboy_core::log_status!(
                        "release",
                        "Failed to prepare '{}': {}",
                        component.id,
                        error
                    );
                    failed(&component.id, error.to_string())
                }
            }
        })
        .collect()
}

fn failed(component_id: &str, error: String) -> BatchReleaseComponentResult {
    BatchReleaseComponentResult {
        component_id: component_id.to_string(),
        status: "failed".to_string(),
        error: Some(error),
        result: None,
    }
}

/// The local release of a component whose preparation ran to completion.
fn prepared(result: &BatchReleaseComponentResult) -> Option<CombinedRelease> {
    if result.status != "released" {
        return None;
    }
    let command = result.result.as_ref()?;
    Some(CombinedRelease {
        component_id: result.component_id.clone(),
        version: command.new_version.clone()?,
        tag: command.tag.clone()?,
    })
}

fn mark_pushed(result: &mut BatchReleaseComponentResult, commit: &str) {
    if prepared(result).is_none() {
        return;
    }
    let next = format!("homeboy release {} --head --apply", result.component_id);
    set_status(result, PUSHED_STATUS, |command| {
        command.release_summary = vec![format!(
            "Pushed {}; check out the tag and run `{next}` to publish it",
            command.tag.as_deref().unwrap_or_default()
        )];
        command.continuation_command = Some(next.clone());
        // The tag step recorded the component's own commit, which is gone when
        // the releases were combined.
        let steps = command.run.iter_mut().flat_map(|run| &mut run.result.steps);
        for data in steps
            .filter(|step| step.step_type == "git.tag")
            .filter_map(|step| step.data.as_mut())
        {
            data["head"] = serde_json::json!(commit);
        }
    });
}

fn mark_push_failed(result: &mut BatchReleaseComponentResult, reason: &str) {
    if prepared(result).is_none() {
        return;
    }
    result.error = Some(reason.to_string());
    set_status(result, "failed", |command| {
        // The tag was deleted with its commit.
        command.tag = None;
        command.release_summary = vec![reason.to_string()];
    });
}

fn set_status(
    result: &mut BatchReleaseComponentResult,
    status: &str,
    update: impl FnOnce(&mut ReleaseCommandResult),
) {
    result.status = status.to_string();
    if let Some(command) = result.result.as_mut() {
        command.status = status.to_string();
        update(command);
    }
}

impl Checkout {
    /// The one clean default-branch checkout that holds every component.
    fn shared_by<'a>(components: impl Iterator<Item = &'a Component>) -> Result<Self> {
        let mut root: Option<String> = None;
        for component in components {
            let component_root = git::get_git_root(&component.local_path)?;
            if root.as_ref().is_some_and(|root| *root != component_root) {
                return Err(refusal(format!(
                    "'{}' is in a different repository than the other components",
                    component.id
                )));
            }
            if !super::workspace::in_place_eligible(component, false, false) {
                return Err(refusal(format!(
                    "{component_root} is not a clean checkout of the default branch"
                )));
            }
            root = Some(component_root);
        }
        let root = root.ok_or_else(|| refusal("no component could be resolved".to_string()))?;
        let path = Path::new(&root);
        Ok(Self {
            remote: git::resolve_default_remote(path),
            branch: git::default_branch_name(path).unwrap_or_else(|| "main".to_string()),
            root,
        })
    }

    fn git(&self, args: &[&str], context: &str) -> Result<String> {
        git::run_git(Path::new(&self.root), args, context).map(|out| out.trim().to_string())
    }

    fn fetch_tip(&self) -> Result<String> {
        git::fetch_origin(&self.root)?;
        let reference = format!("refs/remotes/{}/{}^{{commit}}", self.remote, self.branch);
        self.git(&["rev-parse", "--verify", &reference], "resolve remote tip")
    }

    /// Move the checkout to the remote tip and return it. Refuses when the
    /// branch holds unpushed commits, which the shared push would publish.
    fn sync(&self) -> Result<String> {
        let tip = self.fetch_tip()?;
        if !git::is_ancestor(&self.root, "HEAD", &tip)? {
            return Err(refusal(format!(
                "local {} has commits that are not on {}",
                self.branch, self.remote
            )));
        }
        self.reset_to(&tip)?;
        Ok(tip)
    }

    fn reset_to(&self, commit: &str) -> Result<()> {
        self.git(
            &["reset", "--hard", "--quiet", commit],
            "move release branch",
        )
        .map(|_| ())
    }

    /// Fold the local release commits since `base` into one that carries every
    /// tag. The tree is unchanged, so it holds exactly the prepared releases.
    fn combine(&self, releases: &[CombinedRelease], base: &str) -> Result<()> {
        if releases.len() < 2 {
            return Ok(());
        }
        let message = git::combined_release_message(releases);
        self.git(
            &["reset", "--soft", base],
            "combine component release commits",
        )?;
        self.git(
            &["commit", "--quiet", "-m", &message],
            "create combined release commit",
        )?;
        for CombinedRelease { tag, .. } in releases {
            let annotation = format!("Release {tag}");
            self.git(
                &["tag", "--force", "-a", tag, "-m", &annotation],
                "tag combined release commit",
            )?;
        }
        Ok(())
    }

    fn push(&self, tags: &[String]) -> Result<()> {
        let branch = format!("HEAD:refs/heads/{}", self.branch);
        let tag_refs: Vec<String> = tags.iter().map(|tag| format!("refs/tags/{tag}")).collect();
        let mut args = vec!["push", "--atomic", self.remote.as_str(), branch.as_str()];
        args.extend(tag_refs.iter().map(String::as_str));
        let Err(error) = self.git(&args, "push release commit and tags") else {
            return Ok(());
        };
        // The connection can drop after the remote accepted the push. It is
        // atomic, so the branch at our commit proves the tags landed too.
        let head = git::get_head_commit(&self.root)?;
        if git::remote_branch_commit(&self.root, &self.branch)?.as_deref() == Some(&head) {
            return Ok(());
        }
        Err(error)
    }

    /// Remove the local release commit and tags of a push that never landed.
    fn discard(&self, tags: &[String], base: &str) -> Result<()> {
        self.reset_to(base)?;
        for tag in tags {
            self.git(&["tag", "-d", tag], "delete unpushed release tag")?;
        }
        Ok(())
    }
}

fn refusal(problem: String) -> Error {
    Error::validation_invalid_argument(
        "single-push",
        format!("--single-push: {problem}"),
        None,
        None,
    )
}

#[cfg(test)]
#[path = "single_push_tests.rs"]
mod tests;
