//! Snapshot manifest children into literal workflow items on the controller.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use homeboy::core::worktree_provider::native_handle_for_branch;
use homeboy::core::{Error, Result};
use homeboy_engine_primitives::{
    content_hash::sha256_hex,
    identifier::{slugify, SlugStyle},
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestItem {
    prompt_file: PathBuf,
    slug: Option<String>,
    branch: Option<String>,
    task_url: Option<String>,
    /// Prerequisites this child waits for, as `agent-task cook --after`.
    #[serde(default)]
    after: Vec<String>,
}

pub(super) fn snapshot(path: &Path, prefix: &str, component: &str) -> Result<Vec<Value>> {
    let source = read(path)?;
    let items: Vec<ManifestItem> = serde_json::from_str(&source)
        .map_err(|error| invalid(path, format!("expected a JSON array of tasks: {error}")))?;
    if items.is_empty() {
        return Err(invalid(path, "manifest must declare at least one task"));
    }
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let mut branches = BTreeSet::new();
    let mut worktrees = BTreeSet::new();
    items.into_iter().enumerate().map(|(index, item)| {
        let fail = |message: &str| invalid(path, format!("item {}: {message}", index + 1));
        if let Some(url) = &item.task_url {
            reqwest::Url::parse(url).map_err(|_| fail("task_url must be an absolute URL"))?;
        }
        let branch = match (item.branch, item.slug, item.task_url.as_deref()) {
            (Some(_), Some(_), _) => return Err(fail("use either branch or slug, not both")),
            (Some(branch), None, _) => branch,
            (None, Some(slug), _) if !slug.is_empty() && slugify(&slug, SlugStyle::CookBatch) == slug => {
                format!("{}/{slug}", prefix.trim_matches('/'))
            }
            (None, Some(_), _) => return Err(fail("slug must contain only lowercase letters, digits, hyphens or underscores")),
            (None, None, Some(url)) => format!("{}/task-{}", prefix.trim_matches('/'), &sha256_hex(url.as_bytes())[..12]),
            (None, None, None) => return Err(fail("branch or slug is required without task_url")),
        };
        // Validate literal refs (not Git's special @{-1} branch shorthand).
        if branch.starts_with('-') || homeboy_core::git::run_git_trimmed(
            Path::new("."), &["check-ref-format", &format!("refs/heads/{branch}")],
        ).is_err() {
            return Err(fail("invalid Git branch name"));
        }
        let worktree = native_handle_for_branch(component, &branch)?;
        if !branches.insert(branch.clone()) || !worktrees.insert(worktree.clone()) {
            return Err(fail("duplicate branch or worktree identity"));
        }
        for after in &item.after {
            homeboy::agents::agent_task_prerequisites::CookPrerequisite::parse(after)
                .map_err(|error| fail(&format!("after: {error}")))?;
        }
        let prompt = read(&directory.join(item.prompt_file))?;
        if prompt.trim().is_empty() {
            return Err(fail("prompt file must not be empty"));
        }
        let mut child = json!({"task_url": item.task_url, "prompt": prompt, "branch": branch, "worktree": worktree});
        if !item.after.is_empty() {
            child["after"] = json!(item.after);
        }
        Ok(child)
    }).collect()
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path)
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))
}

fn invalid(path: &Path, message: impl Into<String>) -> Error {
    Error::validation_invalid_argument(
        "manifest",
        message.into(),
        Some(path.display().to_string()),
        None,
    )
}
