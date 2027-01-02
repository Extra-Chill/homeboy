//! Multi-component Cook (#20274).
//!
//! One Cook task can span several components, for example a producer and the
//! consumer of its contract. The first `--repo` is the primary component: the
//! provider runs in its attempt workspace and its pull request is the Cook's
//! own. Every further `--repo` is a linked component with its own
//! Homeboy-managed worktree on the Cook's branch. Verify gates reach every
//! candidate through `{workspace:<component>}` placeholders, and finalization
//! publishes one pull request per changed linked component, each linking the
//! others in the declared merge order (the `--repo` order).
//!
//! This module owns that contract: the persisted component set, placeholder
//! validation and binding, and linked publication. Automated merging in that
//! order is a separate step (#20277) and is not performed here.

use std::collections::BTreeSet;
use std::path::Path;

use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::agent_task_finalization::{AgentTaskPrFinalizationBackend, AgentTaskPrRef};

pub const AGENT_TASK_LINKED_COMPONENTS_SCHEMA: &str = "homeboy/agent-task-linked-components/v1";
pub const AGENT_TASK_LINKED_PUBLICATION_SCHEMA: &str = "homeboy/agent-task-linked-publication/v1";

const PLACEHOLDER_PREFIX: &str = "{workspace:";
const SECTION_START: &str = "<!-- homeboy:linked-pull-requests -->";
const SECTION_END: &str = "<!-- /homeboy:linked-pull-requests -->";

/// The components one Cook task spans. Persisted with the Cook's gate policy
/// so gates, retries and finalization all read the same set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskLinkedComponents {
    pub schema: String,
    /// Component the provider works in; its pull request is the Cook's own.
    pub primary: String,
    /// Every other component, in declared `--repo` order.
    pub linked: Vec<AgentTaskLinkedComponent>,
}

/// One linked component's Homeboy-managed worktree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskLinkedComponent {
    pub component: String,
    pub handle: String,
    pub path: String,
    pub branch: String,
    pub base: String,
    /// Commit the worktree started from; an unchanged worktree publishes nothing.
    pub base_sha: String,
}

impl AgentTaskLinkedComponents {
    pub fn new(primary: impl Into<String>, linked: Vec<AgentTaskLinkedComponent>) -> Self {
        Self {
            schema: AGENT_TASK_LINKED_COMPONENTS_SCHEMA.to_string(),
            primary: primary.into(),
            linked,
        }
    }

    /// Declared merge order: the `--repo` order, primary first.
    pub fn merge_order(&self) -> Vec<&str> {
        std::iter::once(self.primary.as_str())
            .chain(
                self.linked
                    .iter()
                    .map(|component| component.component.as_str()),
            )
            .collect()
    }

    /// Replace every `{workspace:<component>}` in a gate command with that
    /// component's candidate path. The primary candidate is the gate root.
    pub fn bind_placeholders(&self, command: &str, primary_root: &Path) -> String {
        let mut bound = command.replace(
            &placeholder(&self.primary),
            &primary_root.display().to_string(),
        );
        for component in &self.linked {
            bound = bound.replace(&placeholder(&component.component), &component.path);
        }
        bound
    }

    /// Text that tells the provider where the linked worktrees are.
    pub fn provider_prompt_section(&self) -> String {
        let mut section = format!(
            "\n\n## Linked component worktrees\n\nThis task spans several components. You are working in `{}`. Make the matching changes to each linked component directly in its worktree; Homeboy verifies and publishes them together, merged in this order: {}.\n",
            self.primary,
            self.merge_order().join(" → ")
        );
        for component in &self.linked {
            section.push_str(&format!(
                "\n- `{}`: {} (branch `{}`)",
                component.component, component.path, component.branch
            ));
        }
        section.push('\n');
        section
    }
}

fn placeholder(component: &str) -> String {
    format!("{PLACEHOLDER_PREFIX}{component}}}")
}

/// Component names a command references through `{workspace:<component>}`.
pub fn referenced_workspace_components(command: &str) -> BTreeSet<String> {
    let mut components = BTreeSet::new();
    let mut rest = command;
    while let Some(start) = rest.find(PLACEHOLDER_PREFIX) {
        let tail = &rest[start + PLACEHOLDER_PREFIX.len()..];
        let Some(end) = tail.find('}') else { break };
        components.insert(tail[..end].to_string());
        rest = &tail[end + 1..];
    }
    components
}

/// Refuse a gate that names a component this Cook does not declare. A Cook
/// with a single `--repo` declares no workspace placeholders at all.
pub fn validate_workspace_placeholders<'a>(
    commands: impl IntoIterator<Item = &'a String>,
    declared: &[&str],
) -> Result<()> {
    for command in commands {
        for component in referenced_workspace_components(command) {
            if declared.len() < 2 {
                return Err(Error::validation_invalid_argument(
                    "verify",
                    format!(
                        "gate placeholder {{workspace:{component}}} needs a multi-component Cook; repeat --repo for each component the gate reads"
                    ),
                    Some(command.clone()),
                    None,
                ));
            }
            if !declared.contains(&component.as_str()) {
                return Err(Error::validation_invalid_argument(
                    "verify",
                    format!(
                        "gate placeholder {{workspace:{component}}} names no component of this Cook; declared components: {}",
                        declared.join(", ")
                    ),
                    Some(command.clone()),
                    None,
                ));
            }
        }
    }
    Ok(())
}

/// The primary pull request linked publication attaches to.
#[derive(Debug, Clone)]
pub struct AgentTaskLinkedPrimary<'a> {
    pub path: &'a str,
    pub pr: AgentTaskPrRef,
    pub title: &'a str,
}

/// One entry of the declared merge order, as published.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskLinkedPullRequest {
    pub position: usize,
    pub component: String,
    /// `primary`, `created`, `updated` (an open PR already existed) or
    /// `unchanged` (the linked worktree has no change; nothing published).
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

/// Run evidence for a multi-component publication.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskLinkedPublication {
    pub schema: String,
    pub merge_order: Vec<AgentTaskLinkedPullRequest>,
}

/// Commit each changed linked worktree, push its branch, open (or reuse) its
/// pull request, then rewrite every pull request's linked section, the
/// primary's included, so each names the others in merge order.
pub fn publish_linked_pull_requests<B: AgentTaskPrFinalizationBackend + ?Sized>(
    backend: &mut B,
    components: &AgentTaskLinkedComponents,
    primary: AgentTaskLinkedPrimary<'_>,
) -> Result<AgentTaskLinkedPublication> {
    publish_linked_pull_requests_guarded(backend, components, primary, None)
}

pub(crate) fn publish_linked_pull_requests_guarded<B: AgentTaskPrFinalizationBackend + ?Sized>(
    backend: &mut B,
    components: &AgentTaskLinkedComponents,
    primary: AgentTaskLinkedPrimary<'_>,
    incomplete_draft_prs: Option<&[String]>,
) -> Result<AgentTaskLinkedPublication> {
    let mut merge_order = vec![AgentTaskLinkedPullRequest {
        position: 1,
        component: components.primary.clone(),
        status: "primary".to_string(),
        pr_number: Some(primary.pr.number),
        pr_url: Some(primary.pr.url.clone()),
        head_sha: None,
    }];
    let mut published = Vec::new();
    for (index, component) in components.linked.iter().enumerate() {
        let path = Path::new(&component.path);
        homeboy_core::git::stage_all(path)?;
        if homeboy_core::git::has_staged_changes(path)? {
            backend.validate_publication_identity(&component.path)?;
            homeboy_core::git::run_git(
                path,
                &["commit", "-m", primary.title],
                "git commit linked component",
            )?;
        }
        let head_sha = homeboy_core::git::rev_parse(path, "HEAD").ok_or_else(|| {
            Error::internal_unexpected(format!(
                "linked component {} has no HEAD commit at {}",
                component.component, component.path
            ))
        })?;
        let mut entry = AgentTaskLinkedPullRequest {
            position: index + 2,
            component: component.component.clone(),
            status: "unchanged".to_string(),
            pr_number: None,
            pr_url: None,
            head_sha: Some(head_sha.clone()),
        };
        if head_sha != component.base_sha {
            let mut connection = backend.publication_connection(&component.path, true)?;
            let expected =
                backend.publication_head_sha(&connection, &component.path, &component.branch)?;
            let existing = backend.find_open_pr(
                &connection,
                Some(&component.component),
                &component.path,
                &component.base,
                &component.branch,
            )?;
            if let Some(pr) = &existing {
                crate::agent_task_finalization::guard_incomplete_draft_target(
                    incomplete_draft_prs,
                    pr,
                )?;
            }
            backend.push_branch(
                &mut connection,
                &component.path,
                &head_sha,
                &component.branch,
                expected.as_deref(),
            )?;
            let (status, pr) = match existing {
                Some(existing) => ("updated", existing),
                None => (
                    "created",
                    backend.create_pr(
                        &connection,
                        Some(&component.component),
                        &component.path,
                        &component.base,
                        &component.branch,
                        primary.title,
                        &linked_pr_intro(&primary.pr.url),
                        primary.pr.is_draft || incomplete_draft_prs.is_some(),
                    )?,
                ),
            };
            entry.status = status.to_string();
            entry.pr_number = Some(pr.number);
            entry.pr_url = Some(pr.url.clone());
            published.push((component, pr, connection));
        }
        merge_order.push(entry);
    }
    for (component, pr, connection) in &published {
        let body = with_linked_section(&linked_pr_intro(&primary.pr.url), &merge_order, &pr.url);
        backend.update_pr(
            connection,
            Some(&component.component),
            &component.path,
            pr.number,
            primary.title,
            &body,
        )?;
    }
    let connection = backend.publication_connection(primary.path, true)?;
    let primary_body = backend
        .open_pr_text(
            &connection,
            Some(&components.primary),
            primary.path,
            primary.pr.number,
        )?
        .body
        .unwrap_or_default();
    backend.update_pr(
        &connection,
        Some(&components.primary),
        primary.path,
        primary.pr.number,
        primary.title,
        &with_linked_section(&primary_body, &merge_order, &primary.pr.url),
    )?;
    Ok(AgentTaskLinkedPublication {
        schema: AGENT_TASK_LINKED_PUBLICATION_SCHEMA.to_string(),
        merge_order,
    })
}

fn linked_pr_intro(primary_url: &str) -> String {
    format!("Linked change of the multi-component Cook whose primary pull request is {primary_url}. Review and verification evidence lives there.")
}

/// Replace (or append) the generated linked section of a pull request body.
fn with_linked_section(
    body: &str,
    merge_order: &[AgentTaskLinkedPullRequest],
    own: &str,
) -> String {
    let retained = match (body.find(SECTION_START), body.find(SECTION_END)) {
        (Some(start), Some(end)) if end > start => {
            format!("{}{}", &body[..start], &body[end + SECTION_END.len()..])
        }
        _ => body.to_string(),
    };
    let mut section =
        format!("{SECTION_START}\n## Linked pull requests\n\nMerge in this order:\n\n");
    for entry in merge_order {
        let target = match &entry.pr_url {
            Some(url) if url == own => "this pull request".to_string(),
            Some(url) => url.clone(),
            None => "no change".to_string(),
        };
        section.push_str(&format!(
            "{}. `{}`: {}\n",
            entry.position, entry.component, target
        ));
    }
    section.push_str(SECTION_END);
    format!("{}\n\n{section}\n", retained.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn components() -> AgentTaskLinkedComponents {
        AgentTaskLinkedComponents::new(
            "consumer",
            vec![AgentTaskLinkedComponent {
                component: "producer".into(),
                handle: "producer@fix-1".into(),
                path: "/work/producer@fix-1".into(),
                branch: "fix/1".into(),
                base: "trunk".into(),
                base_sha: "abc".into(),
            }],
        )
    }

    #[test]
    fn placeholders_bind_every_declared_candidate_and_refuse_unknown_components() {
        let linked = components();
        assert_eq!(
            linked.bind_placeholders(
                "run {workspace:producer} --against {workspace:consumer}",
                Path::new("/gate/root")
            ),
            "run /work/producer@fix-1 --against /gate/root"
        );
        let declared = linked.merge_order();
        assert!(validate_workspace_placeholders(
            &["test -d {workspace:producer}".to_string()],
            &declared
        )
        .is_ok());
        let unknown =
            validate_workspace_placeholders(&["test -d {workspace:other}".to_string()], &declared)
                .unwrap_err();
        assert!(unknown
            .message
            .contains("declared components: consumer, producer"));
        let single = validate_workspace_placeholders(
            &["test -d {workspace:consumer}".to_string()],
            &["consumer"],
        )
        .unwrap_err();
        assert!(single.message.contains("repeat --repo"));
    }

    #[test]
    fn linked_section_is_replaced_not_duplicated() {
        let order = vec![
            AgentTaskLinkedPullRequest {
                position: 1,
                component: "consumer".into(),
                status: "primary".into(),
                pr_number: Some(7),
                pr_url: Some("https://example.test/consumer/pull/7".into()),
                head_sha: None,
            },
            AgentTaskLinkedPullRequest {
                position: 2,
                component: "producer".into(),
                status: "created".into(),
                pr_number: Some(9),
                pr_url: Some("https://example.test/producer/pull/9".into()),
                head_sha: Some("def".into()),
            },
        ];
        let once = with_linked_section(
            "Primary body",
            &order,
            "https://example.test/consumer/pull/7",
        );
        let twice = with_linked_section(&once, &order, "https://example.test/consumer/pull/7");
        assert_eq!(once, twice);
        assert!(once.contains("1. `consumer`: this pull request"));
        assert!(once.contains("2. `producer`: https://example.test/producer/pull/9"));
    }
}
