use regex::Regex;
use semver::Version;
use serde::Serialize;

use crate::engine::command;
use crate::error::Result;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

// Docs file patterns for categorizing commits
const DOCS_FILE_EXTENSIONS: [&str; 1] = [".md"];
const DOCS_DIRECTORIES: [&str; 1] = ["docs/"];

// Git log field/record separators — ASCII control characters that won't appear in commit text.
// Used to reliably split multi-line commit bodies from hash and subject.
const FIELD_SEP: char = '\x1e'; // ASCII Record Separator — separates hash|subject|body
const RECORD_SEP: char = '\x1f'; // ASCII Unit Separator — separates commits

/// Context for a component that lives inside a monorepo.
///
/// When a component's `local_path` is a subdirectory of the git root,
/// release operations need to scope commits and tags to that subdirectory.
#[derive(Debug, Clone)]
pub struct MonorepoContext {
    /// The git repository root path.
    pub git_root: String,
    /// Relative path from git root to the component (e.g. "api-client").
    pub path_prefix: String,
    /// Pathspecs used to scope release commit collection.
    pub path_prefixes: Vec<String>,
    /// Tag prefix for this component (e.g. "api-client"), used to create
    /// tags like `api-client-v1.0.0`.
    pub tag_prefix: String,
}

impl MonorepoContext {
    /// Detect whether a component lives in a monorepo.
    ///
    /// Returns Some(context) if the component's path is a subdirectory of
    /// the git root, None if it IS the root (single-repo component).
    pub fn detect(local_path: &str, component_id: &str) -> Option<Self> {
        let path_prefix = super::get_component_path_prefix(local_path)?;
        let git_root = super::get_git_root(local_path).ok()?;

        Some(MonorepoContext {
            git_root,
            path_prefix: path_prefix.clone(),
            path_prefixes: vec![path_prefix.clone()],
            // Use component_id for tag prefix — it's the canonical name
            tag_prefix: component_id.to_string(),
        })
    }
}

#[derive(Debug, Clone, Serialize)]

pub struct CommitInfo {
    pub hash: String,
    pub subject: String,
    pub category: CommitCategory,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum CommitCategory {
    Breaking,
    Feature,
    Fix,
    Perf,
    Refactor,
    Revert,
    Docs,
    Chore,
    Test,
    Ci,
    Build,
    Style,
    Merge,
    Release,
    Other,
}

/// Semantic version bump levels in ascending order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SemverBump {
    Patch,
    Minor,
    Major,
}

/// Static metadata for a [`SemverBump`] variant.
///
/// Centralizing label and rank in one descriptor keeps variant additions
/// localized: a new variant only needs one new arm in
/// [`SemverBump::descriptor`] instead of parallel arms scattered across
/// every getter.
struct SemverBumpDescriptor {
    name: &'static str,
    rank: u8,
}

impl SemverBump {
    const fn descriptor(self) -> SemverBumpDescriptor {
        match self {
            SemverBump::Patch => SemverBumpDescriptor {
                name: "patch",
                rank: 1,
            },
            SemverBump::Minor => SemverBumpDescriptor {
                name: "minor",
                rank: 2,
            },
            SemverBump::Major => SemverBumpDescriptor {
                name: "major",
                rank: 3,
            },
        }
    }

    pub fn as_str(&self) -> &'static str {
        self.descriptor().name
    }

    pub fn rank(&self) -> u8 {
        self.descriptor().rank
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "patch" => Some(SemverBump::Patch),
            "minor" => Some(SemverBump::Minor),
            "major" => Some(SemverBump::Major),
            _ => None,
        }
    }
}

impl CommitCategory {
    pub fn prefix(&self) -> Option<&'static str> {
        match self {
            CommitCategory::Breaking => Some("BREAKING"),
            CommitCategory::Feature => Some("feat"),
            CommitCategory::Fix => Some("fix"),
            CommitCategory::Perf => Some("perf"),
            CommitCategory::Refactor => Some("refactor"),
            CommitCategory::Revert => Some("revert"),
            CommitCategory::Docs => Some("docs"),
            CommitCategory::Chore => Some("chore"),
            CommitCategory::Test => Some("test"),
            CommitCategory::Ci => Some("ci"),
            CommitCategory::Build => Some("build"),
            CommitCategory::Style => Some("style"),
            CommitCategory::Merge => None,
            CommitCategory::Release => None,
            CommitCategory::Other => None,
        }
    }

    /// Minimum semver bump this category requires; `None` means the commit
    /// does not make a release on its own.
    pub fn bump(&self) -> Option<SemverBump> {
        match self {
            CommitCategory::Breaking => Some(SemverBump::Major),
            CommitCategory::Feature => Some(SemverBump::Minor),
            CommitCategory::Fix
            | CommitCategory::Perf
            | CommitCategory::Refactor
            | CommitCategory::Revert
            | CommitCategory::Other => Some(SemverBump::Patch),
            CommitCategory::Docs
            | CommitCategory::Chore
            | CommitCategory::Test
            | CommitCategory::Ci
            | CommitCategory::Build
            | CommitCategory::Style
            | CommitCategory::Merge
            | CommitCategory::Release => None,
        }
    }

    /// Map commit category to changelog entry type.
    /// Returns None for categories that do not produce a changelog entry.
    pub fn to_changelog_entry_type(&self) -> Option<&'static str> {
        match self {
            CommitCategory::Feature => Some("added"),
            CommitCategory::Fix | CommitCategory::Revert => Some("fixed"),
            CommitCategory::Breaking
            | CommitCategory::Perf
            | CommitCategory::Refactor
            | CommitCategory::Other => Some("changed"),
            CommitCategory::Docs
            | CommitCategory::Chore
            | CommitCategory::Test
            | CommitCategory::Ci
            | CommitCategory::Build
            | CommitCategory::Style
            | CommitCategory::Merge
            | CommitCategory::Release => None,
        }
    }
}

/// Parse a commit subject into a category based on conventional commit format.
/// Subject-only variant — delegates to `classify_commit` with no body.
#[cfg(test)]
pub(crate) fn parse_conventional_commit(subject: &str) -> CommitCategory {
    classify_commit(subject, None, None)
}

/// Full commit classification with optional body text.
///
/// `component_names` is set only when classifying for a monorepo component
/// (see [`component_scope_names`]). A `type(scope)!:` subject whose scopes
/// name none of those components is classified by its type: the `!` belongs
/// to a sibling component. Unscoped `!`, a matching scope, and a
/// `BREAKING CHANGE:` footer stay breaking. `None` keeps single-component
/// classification unchanged.
pub(crate) fn classify_commit(
    subject: &str,
    body: Option<&str>,
    component_names: Option<&[String]>,
) -> CommitCategory {
    let lower = subject.to_lowercase();

    // Detect merge commits first - they should be filtered out
    if lower.starts_with("merge pull request")
        || lower.starts_with("merge branch")
        || lower.starts_with("merge remote-tracking")
        || lower.starts_with("merge origin/")
    {
        return CommitCategory::Merge;
    }

    // Detect version bump / release commits - these are release infrastructure noise.
    // Uses the same patterns as find_version_commit() and find_version_release_commit().
    if is_release_commit(&lower) {
        return CommitCategory::Release;
    }

    // Check subject for breaking change markers
    let foreign_breaking_scope =
        component_names.is_some_and(|names| breaking_scope_is_foreign(&lower, names));
    if lower.contains("breaking change") || (subject.contains("!:") && !foreign_breaking_scope) {
        return CommitCategory::Breaking;
    }

    // Check body for BREAKING CHANGE: or BREAKING-CHANGE: footer (conventional commits spec)
    if let Some(body_text) = body {
        let body_lower = body_text.to_lowercase();
        if body_lower.contains("breaking change:") || body_lower.contains("breaking-change:") {
            return CommitCategory::Breaking;
        }
    }

    conventional_type(&lower).map_or(CommitCategory::Other, |kind| match kind {
        "feat" => CommitCategory::Feature,
        "fix" => CommitCategory::Fix,
        "perf" => CommitCategory::Perf,
        "refactor" => CommitCategory::Refactor,
        "revert" => CommitCategory::Revert,
        "docs" => CommitCategory::Docs,
        "chore" => CommitCategory::Chore,
        "test" => CommitCategory::Test,
        "ci" => CommitCategory::Ci,
        "build" => CommitCategory::Build,
        "style" => CommitCategory::Style,
        _ => CommitCategory::Other,
    })
}

/// True when `subject` (lowercased) has a `type(scope)!:` header whose
/// comma-separated scopes match none of `names` (already normalised).
fn breaking_scope_is_foreign(subject: &str, names: &[String]) -> bool {
    let Some((prefix, _)) = subject.split_once(':') else {
        return false;
    };
    if !is_conventional_prefix(prefix) {
        return false;
    }
    let Some(scoped) = prefix
        .strip_suffix(")!")
        .and_then(|head| head.split_once('('))
        .map(|(_, scope)| scope)
    else {
        return false;
    };
    !scoped
        .split(',')
        .map(normalize_scope_name)
        .any(|scope| names.contains(&scope))
}

fn normalize_scope_name(name: &str) -> String {
    name.trim().to_lowercase().replace('_', "-")
}

/// Names a conventional scope may use for a monorepo component: its id, the
/// id with the repository-name prefix stripped (`extrachill-blog` in repo
/// `extrachill` → `blog`), and its directory basename. Normalised for case
/// and `-`/`_`.
fn component_scope_names(component: &Component, git_root: &str) -> Vec<String> {
    let id = normalize_scope_name(&component.id);
    let basename = |path: &str| {
        Path::new(path)
            .file_name()
            .map(|name| normalize_scope_name(&name.to_string_lossy()))
    };
    let mut names = vec![id.clone()];
    if let Some(stripped) =
        basename(git_root).and_then(|repo| id.strip_prefix(&format!("{repo}-")).map(str::to_string))
    {
        names.push(stripped);
    }
    names.extend(basename(component.local_path.trim_end_matches('/')));
    names.retain(|name| !name.is_empty());
    names.sort();
    names.dedup();
    names
}

/// The type of a `type(scope)!:` conventional header, or `None` when the
/// subject has no such header before its first colon.
fn conventional_type(subject: &str) -> Option<&str> {
    let (prefix, _) = subject.split_once(':')?;
    if !is_conventional_prefix(prefix) {
        return None;
    }
    let kind = prefix.strip_suffix('!').unwrap_or(prefix);
    Some(kind.split_once('(').map_or(kind, |(kind, _)| kind))
}

/// Check if a lowercased commit subject looks like a version bump or release commit.
/// Matches patterns like: "v0.2.3", "bump version to 0.2.3", "release: v1.0.0",
/// "version 0.2.2", "release v0.4.0", "chore(release): v1.0.0".
fn is_release_commit(lower: &str) -> bool {
    // Bare version tag: "v0.2.3" or "0.2.3" (entire subject is just a version)
    if BARE_VERSION_RE.is_match(lower) {
        return true;
    }

    // "bump version to 0.2.3", "bump to v0.2.3", "version bump to 0.2.3"
    if (lower.starts_with("bump")
        || lower.starts_with("version bump")
        || lower.starts_with("version "))
        && VERSION_NUMBER_RE.is_match(lower)
    {
        return true;
    }

    // "release: v0.2.3", "release v0.2.3", "chore(release): v0.2.3"
    if RELEASE_PREFIX_RE.is_match(lower) {
        return true;
    }

    // "release: a v0.2.3, b v1.0.0"
    is_combined_release_subject(lower)
}

// Lazy regex patterns for release commit detection.
// These mirror the patterns in find_version_commit() and find_version_release_commit()
// but are compiled once for use in the hot path of classify_commit().
use std::sync::LazyLock;

use crate::component::{resolve_component_scope, Component, ScopeCommand};
use crate::git::combined_release::{combined_release_covers, is_combined_release_subject};
use crate::git::primitives::{component_path_prefix_in, get_git_root};

/// Matches a subject that is just a version number: "v0.2.3", "0.2.3"
static BARE_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^v?\d+\.\d+(?:\.\d+)?$").expect("Invalid regex"));

/// Matches any string containing a semver-like version number
static VERSION_NUMBER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d+\.\d+(?:\.\d+)?").expect("Invalid regex"));

/// Matches release-prefixed subjects: "release: v0.2.3", "release v0.2.3",
/// "chore(release): v0.2.3"
static RELEASE_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:chore\([^)]*\):\s*v?\d+\.\d+(?:\.\d+)?|release(?:\([^)]*\))?:?\s*v?\d+\.\d+(?:\.\d+)?)")
        .expect("Invalid regex")
});

/// Parse raw git log output that uses FIELD_SEP / RECORD_SEP delimiters
/// into a list of CommitInfo structs with body-aware category classification.
fn parse_commit_records(raw: &str, component_names: Option<&[String]>) -> Vec<CommitInfo> {
    raw.split(RECORD_SEP)
        .filter_map(|record| {
            let record = record.trim();
            if record.is_empty() {
                return None;
            }
            let mut parts = record.splitn(3, FIELD_SEP);
            let hash = parts.next()?.trim().to_string();
            let subject = parts.next()?.trim().to_string();
            let body = parts.next().map(|b| b.trim()).filter(|b| !b.is_empty());
            if hash.is_empty() || subject.is_empty() {
                return None;
            }
            let category = classify_commit(&subject, body, component_names);
            Some(CommitInfo {
                hash,
                subject,
                category,
            })
        })
        .collect()
}

/// Extract version number from a git tag.
/// Handles formats: v1.0.0, 1.0.0, component-v1.0.0
pub fn extract_version_from_tag(tag: &str) -> Option<String> {
    let version_pattern = Regex::new(r"v?(\d+\.\d+(?:\.\d+)?)").ok()?;
    version_pattern
        .captures(tag)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Get the latest exact release tag in the repository.
/// Returns None if no tags exist.
///
/// When `tag_prefix` is provided (e.g. "wordpress"), only matches tags starting
/// with that prefix (e.g. `wordpress-v*`). This enables independent component
/// versioning in monorepos where each component has its own tag namespace.
pub fn get_latest_tag(path: &str) -> Result<Option<String>> {
    get_latest_tag_with_prefix(path, None)
}

/// Get the latest git tag, optionally filtered by a component prefix.
///
/// With prefix "wordpress", matches tags like `wordpress-v1.0.0`.
/// Without prefix, matches exact semver tags like `v1.0.0` or `1.0.0`.
pub fn get_latest_tag_with_prefix(path: &str, tag_prefix: Option<&str>) -> Result<Option<String>> {
    let Some(tags) = command::run_in_optional(
        path,
        "git",
        &["tag", "--merged", "HEAD", "--sort=-v:refname", "--list"],
    ) else {
        return Ok(None);
    };

    Ok(tags
        .lines()
        .filter_map(|tag| {
            let tag = tag.trim();
            exact_release_version_from_tag(tag, tag_prefix)
                .map(|version| (tag.to_string(), version))
        })
        .max_by(|(_, a), (_, b)| a.cmp(b))
        .map(|(tag, _)| tag))
}

/// Get the latest exact release tag regardless of whether it is reachable from HEAD.
pub fn get_latest_tag_any_with_prefix(
    path: &str,
    tag_prefix: Option<&str>,
) -> Result<Option<String>> {
    let Some(tags) = command::run_in_optional(path, "git", &["tag", "--sort=-v:refname", "--list"])
    else {
        return Ok(None);
    };

    Ok(tags
        .lines()
        .filter_map(|tag| {
            let tag = tag.trim();
            exact_release_version_from_tag(tag, tag_prefix)
                .map(|version| (tag.to_string(), version))
        })
        .max_by(|(_, a), (_, b)| a.cmp(b))
        .map(|(tag, _)| tag))
}

/// Bounded equivalent of [`get_latest_tag_any_with_prefix`] for interactive
/// status operations.
pub fn get_latest_tag_any_with_prefix_with_timeout(
    path: &str,
    tag_prefix: Option<&str>,
    timeout: Duration,
) -> Result<Option<String>> {
    let tags = super::run_git_with_env_timeout(
        Path::new(path),
        &["tag", "--sort=-v:refname", "--list"],
        "status git latest tag",
        &[],
        timeout,
    )?;
    Ok(tags
        .lines()
        .filter_map(|tag| {
            let tag = tag.trim();
            exact_release_version_from_tag(tag, tag_prefix)
                .map(|version| (tag.to_string(), version))
        })
        .max_by(|(_, left), (_, right)| left.cmp(right))
        .map(|(tag, _)| tag))
}

/// A stable release coordinate discovered from a remote tag namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteReleaseCoordinate {
    pub version: String,
    pub tag: String,
    pub commit: String,
}

/// Resolve the newest stable namespaced release tag directly from a remote.
///
/// The query uses `ls-remote` only, so it does not create or update a checkout.
/// Annotated tags emit both an object and a peeled `^{}` ref; the peeled commit
/// is preferred over the object SHA. A lightweight tag has only its direct SHA.
pub fn get_latest_remote_release_with_prefix(
    repository: &str,
    tag_prefix: Option<&str>,
    timeout: Duration,
) -> Result<Option<RemoteReleaseCoordinate>> {
    latest_remote_release(repository, tag_prefix, None, timeout)
}

/// Like the generic release lookup, but only considers `<id>-vX.Y.Z` tags.
pub(crate) fn latest_remote_extension_release(
    repository: &str,
    id: &str,
    timeout: Duration,
) -> Result<Option<RemoteReleaseCoordinate>> {
    latest_remote_release(repository, Some(id), Some(&format!("{id}-v")), timeout)
}

fn latest_remote_release(
    repository: &str,
    tag_prefix: Option<&str>,
    required_prefix: Option<&str>,
    timeout: Duration,
) -> Result<Option<RemoteReleaseCoordinate>> {
    let pattern = required_prefix.map(|prefix| format!("refs/tags/{prefix}*"));
    let mut args = vec!["ls-remote", "--tags", "--", repository];
    args.extend(pattern.as_deref());
    let output = super::run_git_with_env_timeout(
        Path::new("."),
        &args,
        "resolve remote release coordinates",
        &[],
        timeout,
    )?;
    let mut commits = HashMap::new();
    let mut peeled = HashMap::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let Some(commit) = fields.next() else {
            continue;
        };
        let Some(reference) = fields.next() else {
            continue;
        };
        let Some(tag) = reference.strip_prefix("refs/tags/") else {
            continue;
        };
        if let Some(tag) = tag.strip_suffix("^{}") {
            peeled.insert(tag.to_string(), commit.to_string());
        } else {
            commits.insert(tag.to_string(), commit.to_string());
        }
    }

    Ok(commits
        .into_iter()
        .filter(|(tag, _)| required_prefix.is_none_or(|prefix| tag.starts_with(prefix)))
        .filter_map(|(tag, commit)| {
            let version = exact_release_version_from_tag(&tag, tag_prefix)?;
            let commit = peeled.get(&tag).cloned().unwrap_or(commit);
            Some((version, tag, commit))
        })
        .max_by(|(left, ..), (right, ..)| left.cmp(right))
        .map(|(version, tag, commit)| RemoteReleaseCoordinate {
            version: version.to_string(),
            tag,
            commit,
        }))
}

/// Get the previous release tag reachable from `current_tag`.
///
/// In monorepos, `tag_prefix` scopes the search to the component tag namespace.
pub fn get_previous_tag_before_with_prefix(
    path: &str,
    current_tag: &str,
    tag_prefix: Option<&str>,
) -> Result<Option<String>> {
    let Some(current_version) = exact_release_version_from_tag(current_tag, tag_prefix) else {
        return Ok(None);
    };

    let Some(tags) = command::run_in_optional(
        path,
        "git",
        &[
            "tag",
            "--merged",
            current_tag,
            "--sort=-v:refname",
            "--list",
        ],
    ) else {
        return Ok(None);
    };

    Ok(tags
        .lines()
        .filter_map(|tag| {
            let tag = tag.trim();
            if tag == current_tag {
                return None;
            }
            let version = exact_release_version_from_tag(tag, tag_prefix)?;
            if version < current_version {
                Some((tag.to_string(), version))
            } else {
                None
            }
        })
        .max_by(|(_, a), (_, b)| a.cmp(b))
        .map(|(tag, _)| tag))
}

/// Get the highest release tag lower than `current_tag` regardless of ancestry.
///
/// This is deliberately broader than [`get_previous_tag_before_with_prefix`],
/// which only returns tags merged into `current_tag`. Release-note planning uses
/// this to fail closed when a prior published tag exists on a side branch and
/// would otherwise be skipped, causing generated notes to duplicate an older
/// release range.
pub fn get_previous_tag_before_any_with_prefix(
    path: &str,
    current_tag: &str,
    tag_prefix: Option<&str>,
) -> Result<Option<String>> {
    let Some(current_version) = exact_release_version_from_tag(current_tag, tag_prefix) else {
        return Ok(None);
    };

    let Some(tags) = command::run_in_optional(path, "git", &["tag", "--sort=-v:refname", "--list"])
    else {
        return Ok(None);
    };

    Ok(tags
        .lines()
        .filter_map(|tag| {
            let tag = tag.trim();
            if tag == current_tag {
                return None;
            }
            let version = exact_release_version_from_tag(tag, tag_prefix)?;
            if version < current_version {
                Some((tag.to_string(), version))
            } else {
                None
            }
        })
        .max_by(|(_, a), (_, b)| a.cmp(b))
        .map(|(tag, _)| tag))
}

fn exact_release_version_from_tag(tag: &str, tag_prefix: Option<&str>) -> Option<Version> {
    let tag = match tag_prefix {
        Some(prefix) => tag.strip_prefix(&format!("{}-", prefix))?,
        None => tag,
    };
    let version = tag.strip_prefix('v').unwrap_or(tag);

    if !is_exact_semver_core(version) {
        return None;
    }

    Version::parse(version).ok()
}

fn is_exact_semver_core(version: &str) -> bool {
    let mut parts = version.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    let Some(minor) = parts.next() else {
        return false;
    };
    let Some(patch) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }

    [major, minor, patch]
        .iter()
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

/// Format the subject consistently with the release tag namespace.
pub fn release_commit_subject(version: &str, prefix: Option<&str>) -> String {
    match prefix {
        Some(prefix) => format!("release({prefix}): v{version}"),
        None => format!("release: v{version}"),
    }
}

/// Legacy unscoped subjects remain valid in every namespace. Scoped subjects
/// are only valid for their owner (and never for an unprefixed component).
fn release_scope_matches(subject: &str, prefix: Option<&str>) -> bool {
    match subject
        .get(..8)
        .filter(|head| head.eq_ignore_ascii_case("release("))
        .and_then(|_| subject.get(8..))
    {
        Some(rest) => rest
            .split_once("):")
            .is_some_and(|(scope, _)| Some(scope) == prefix),
        None => true,
    }
}

/// Recognize a release commit from its full message: the component's own, or a
/// combined one that lists the component. Optionally requires an exact version.
pub fn matches_release_message(message: &str, version: Option<&str>, prefix: Option<&str>) -> bool {
    let subject = message.trim().lines().next().unwrap_or_default();
    matches_release_subject(subject, version, prefix)
        || combined_release_covers(message, version, prefix)
}

/// Recognize the subject of a commit that released only this component,
/// optionally requiring an exact version.
pub fn matches_release_subject(subject: &str, version: Option<&str>, prefix: Option<&str>) -> bool {
    if is_combined_release_subject(subject) || !release_scope_matches(subject, prefix) {
        return false;
    }
    let tail = subject.strip_prefix("release:").or_else(|| {
        subject
            .strip_prefix("release(")
            .and_then(|s| s.split_once("):").map(|(_, tail)| tail))
    });
    let Some(value) = tail.and_then(|s| s.trim().strip_prefix('v')) else {
        return false;
    };
    !value.is_empty() && version.is_none_or(|expected| value == expected)
}

/// Find the most recent commit containing a version number in its message.
/// Matches strict patterns: v1.0.0, bump to X, release X, version X
/// Returns the commit hash if found, None otherwise.
pub fn find_version_commit(path: &str) -> Result<Option<String>> {
    find_version_commit_with_prefix(path, None)
}

pub fn find_version_commit_with_prefix(path: &str, prefix: Option<&str>) -> Result<Option<String>> {
    let stdout = command::run_in(path, "git", &["log", "-200", RELEASE_LOG_FORMAT], "git log")?;

    let version_pattern = Regex::new(
        r"(?i)(?:^v|^version\s+(?:bump\s+(?:to\s+)?)?v?|^bump\s+(?:version\s+)?(?:to\s+)?v?|^(?:chore\([^)]*\):\s*)?release(?:\([^)]*\))?:?\s*v?)(\d+\.\d+(?:\.\d+)?)",
    )
    .expect("Invalid regex pattern");

    Ok(find_in_release_log(&stdout, |message, subject| {
        combined_release_covers(message, None, prefix)
            || (release_scope_matches(subject, prefix) && version_pattern.is_match(subject))
    }))
}

/// `git log` format read by [`find_version_release_in_log`]: the hash and the
/// whole message, separated by [`FIELD_SEP`] and [`RECORD_SEP`].
pub const RELEASE_LOG_FORMAT: &str = "--format=%h%x1e%B%x1f";

/// The hash of the first commit whose `(message, subject)` matches.
fn find_in_release_log(log: &str, matches: impl Fn(&str, &str) -> bool) -> Option<String> {
    log.split(RECORD_SEP).find_map(|record| {
        let (hash, message) = record.trim().split_once(FIELD_SEP)?;
        let subject = message.lines().next().unwrap_or_default();
        matches(message, subject).then(|| hash.to_string())
    })
}

/// Find the commit that released a specific version.
/// Uses strict patterns to avoid false positives - only matches commits that
/// clearly mark a release (e.g., "release: v0.2.0"), not mentions of releases.
pub fn find_version_release_commit(path: &str, version: &str) -> Result<Option<String>> {
    find_version_release_commit_with_prefix(path, version, None)
}

pub fn find_version_release_commit_with_prefix(
    path: &str,
    version: &str,
    prefix: Option<&str>,
) -> Result<Option<String>> {
    let Some(stdout) = command::run_in_optional(path, "git", &["log", "-200", RELEASE_LOG_FORMAT])
    else {
        return Ok(None);
    };
    Ok(find_version_release_in_log(&stdout, version, prefix))
}

/// [`find_version_release_commit_with_prefix`] over [`RELEASE_LOG_FORMAT`]
/// output, for callers that run Git under their own time budget.
pub fn find_version_release_in_log(
    log: &str,
    version: &str,
    prefix: Option<&str>,
) -> Option<String> {
    let escaped_version = regex::escape(version);
    let patterns = [
        format!(
            r"(?i)^(?:chore\([^)]*\):\s*)?release(?:\([^)]*\))?:?\s*v?{}(?:\s|$)",
            escaped_version
        ),
        format!(r"(?i)^v?{}\s*$", escaped_version),
        format!(
            r"(?i)^bump\s+(?:version\s+)?(?:to\s+)?v?{}(?:\s|$)",
            escaped_version
        ),
        // Match "Version X.Y.Z" or "Version bump to X.Y.Z"
        format!(
            r"(?i)^version\s+(?:bump\s+(?:to\s+)?)?v?{}(?:\s|:|-|$)",
            escaped_version
        ),
    ];

    let patterns: Vec<Regex> = patterns.iter().filter_map(|p| Regex::new(p).ok()).collect();

    find_in_release_log(log, |message, subject| {
        combined_release_covers(message, Some(version), prefix)
            || (release_scope_matches(subject, prefix)
                && patterns.iter().any(|pattern| pattern.is_match(subject)))
    })
}

/// Get the last N commits from the repository.
pub fn get_last_n_commits(path: &str, n: usize) -> Result<Vec<CommitInfo>> {
    let stdout = command::run_in(
        path,
        "git",
        &[
            "log",
            &format!("-{}", n),
            &format!("--format=%h{}%s{}%b{}", FIELD_SEP, FIELD_SEP, RECORD_SEP),
        ],
        "git log",
    )?;

    Ok(parse_commit_records(&stdout, None))
}

/// Get commits since a given tag (or all commits if tag is None).
/// Returns commits in reverse chronological order (newest first).
pub fn get_commits_since_tag(path: &str, tag: Option<&str>) -> Result<Vec<CommitInfo>> {
    get_commits_since_tag_for_path(path, tag, None)
}

/// Get commits since a given tag, optionally filtered to only those touching files
/// under `path_prefix` (relative to the git root).
///
/// In a monorepo, `path_prefix` scopes commit collection to a specific component
/// directory (e.g. "wordpress/") so that only commits touching that component's
/// files are included.
pub fn get_commits_since_tag_for_path(
    path: &str,
    tag: Option<&str>,
    path_prefix: Option<&str>,
) -> Result<Vec<CommitInfo>> {
    let path_prefixes = path_prefix.into_iter().collect::<Vec<_>>();
    get_commits_since_tag_for_paths(path, tag, &path_prefixes)
}

/// Get commits since a given tag, optionally filtered to only those touching
/// any of the provided path prefixes relative to the git root.
pub fn get_commits_since_tag_for_paths(
    path: &str,
    tag: Option<&str>,
    path_prefixes: &[&str],
) -> Result<Vec<CommitInfo>> {
    get_commits_since_tag_for_scope(path, tag, path_prefixes, &[], None)
}

/// Get commits in a release scope while honoring both included and excluded
/// repository-relative paths. `component_names` classifies scoped breaking
/// subjects for a monorepo component (see [`classify_commit`]).
pub fn get_commits_since_tag_for_scope(
    path: &str,
    tag: Option<&str>,
    path_prefixes: &[&str],
    excluded_prefixes: &[&str],
    component_names: Option<&[String]>,
) -> Result<Vec<CommitInfo>> {
    let range = tag
        .map(|t| format!("{}..HEAD", t))
        .unwrap_or_else(|| "HEAD".to_string());

    let format_str = format!("--format=%h{}%s{}%b{}", FIELD_SEP, FIELD_SEP, RECORD_SEP);
    let mut args = vec![
        "log".to_string(),
        "--no-merges".to_string(),
        range,
        format_str,
    ];

    // Add path filters for monorepo scoping: `git log <range> -- <path>...`
    if !path_prefixes.is_empty() || !excluded_prefixes.is_empty() {
        args.push("--".to_string());
    }
    for prefix in path_prefixes {
        args.push(prefix.to_string());
    }
    for prefix in excluded_prefixes {
        args.push(format!(":(exclude){prefix}"));
    }

    let args_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let stdout = command::run_in(path, "git", &args_refs, "git log")?;

    Ok(parse_commit_records(&stdout, component_names))
}

/// Collect the authoritative component change set for a release range.
///
/// A commit is included once when it touches any configured release-scope path.
/// Consequently, a commit shared by two components is represented once in each
/// relevant component release, while sibling-only commits are excluded.
pub fn get_component_changes_since_tag(
    component: &Component,
    tag: Option<&str>,
) -> Result<Vec<CommitInfo>> {
    let git_root =
        get_git_root(&component.local_path).unwrap_or_else(|_| component.local_path.clone());
    let component_prefix = component_path_prefix_in(&git_root, &component.local_path);
    let scope = resolve_component_scope(component, ScopeCommand::Release);
    let mut prefixes: Vec<String> = scope
        .include
        .iter()
        .filter_map(|path| normalize_component_change_path(path))
        .collect();
    let mut excluded_prefixes: Vec<String> = scope
        .exclude
        .iter()
        .filter_map(|path| normalize_component_change_path(path))
        .collect();

    if prefixes.is_empty() {
        if let Some(prefix) = component_prefix.clone() {
            prefixes.push(prefix);
        } else if let Some(prefix) = inferred_component_change_prefix(component) {
            prefixes.push(prefix);
        }
    }

    let is_monorepo = component_prefix.is_some();
    if let Some(component_prefix) = component_prefix {
        let component_prefix = component_prefix.trim_end_matches('/');
        prefix_component_paths(&mut prefixes, component_prefix);
        prefix_component_paths(&mut excluded_prefixes, component_prefix);
    }

    prefixes.sort();
    prefixes.dedup();
    excluded_prefixes.sort();
    excluded_prefixes.dedup();
    let prefixes: Vec<&str> = prefixes.iter().map(String::as_str).collect();
    let excluded_prefixes: Vec<&str> = excluded_prefixes.iter().map(String::as_str).collect();
    // Only a component inside a monorepo filters scoped `!` by its names.
    let component_names = is_monorepo.then(|| component_scope_names(component, &git_root));
    get_commits_since_tag_for_scope(
        &git_root,
        tag,
        &prefixes,
        &excluded_prefixes,
        component_names.as_deref(),
    )
}

fn prefix_component_paths(paths: &mut [String], component_prefix: &str) {
    for path in paths {
        if path != component_prefix && !path.starts_with(&format!("{component_prefix}/")) {
            *path = format!("{component_prefix}/{path}");
        }
    }
}

fn normalize_component_change_path(path: &str) -> Option<String> {
    let mut path = path.trim().trim_start_matches("./").trim_matches('/');
    if let Some(wildcard) = path.find('*') {
        path = path[..wildcard].trim_end_matches('/');
    }
    (!path.is_empty() && path != ".").then(|| path.to_string())
}

fn inferred_component_change_prefix(component: &Component) -> Option<String> {
    let mut paths: Vec<String> = component
        .version_targets
        .as_ref()
        .into_iter()
        .flatten()
        .filter_map(|target| normalize_component_change_path(&target.file))
        .collect();
    if let Some(target) = component.changelog_target.as_deref() {
        if let Some(path) = normalize_component_change_path(target) {
            paths.push(path);
        }
    }

    let first = paths.first()?;
    let mut prefix: Vec<&str> = first.split('/').collect();
    prefix.pop()?;
    for path in &paths[1..] {
        let mut directories: Vec<&str> = path.split('/').collect();
        directories.pop()?;
        let shared = prefix
            .iter()
            .zip(&directories)
            .take_while(|(left, right)| left == right)
            .count();
        prefix.truncate(shared);
    }
    (!prefix.is_empty()).then(|| prefix.join("/"))
}

/// List the commits reachable from `tip` but not from `base` (the `base..tip`
/// range), newest first.
///
/// Used by the release push recovery to surface exactly which commits/PRs landed
/// on the remote branch during the release window (issue #6141). Merge commits
/// are kept so squash-merged PR commits are visible to operators.
pub fn get_commits_in_range(path: &str, base: &str, tip: &str) -> Result<Vec<CommitInfo>> {
    let range = format!("{}..{}", base, tip);
    let format_str = format!("--format=%h{}%s{}%b{}", FIELD_SEP, FIELD_SEP, RECORD_SEP);
    let stdout = command::run_in(
        path,
        "git",
        &["log", range.as_str(), format_str.as_str()],
        "git log",
    )?;

    Ok(parse_commit_records(&stdout, None))
}

/// Counts of commits categorized by type.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CommitCounts {
    pub total: u32,
    pub code: u32,
    pub docs_only: u32,
}

/// Get the list of files changed by a specific commit.
pub(crate) fn get_commit_files(path: &str, commit_hash: &str) -> Result<Vec<String>> {
    let stdout = command::run_in(
        path,
        "git",
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            commit_hash,
        ],
        "git diff-tree",
    )?;

    Ok(stdout
        .lines()
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect())
}

/// Check if a file path is considered a docs file.
/// Returns true for *.md files and files in docs/ directories.
pub fn is_docs_file(file_path: &str) -> bool {
    // Check file extension
    for ext in DOCS_FILE_EXTENSIONS {
        if file_path.ends_with(ext) {
            return true;
        }
    }

    // Check if in docs/ directory (at any depth)
    for dir in DOCS_DIRECTORIES {
        if file_path.starts_with(dir) || file_path.contains(&format!("/{}", dir)) {
            return true;
        }
    }

    false
}

/// Check if a commit only touches documentation files.
/// Uses belt-and-suspenders approach:
/// 1. Fast path: commits with `docs:` prefix (CommitCategory::Docs) are docs-only
/// 2. Fallback: check all changed files match docs patterns
pub(crate) fn is_docs_only_commit(path: &str, commit: &CommitInfo) -> bool {
    // Fast path: conventional commit prefix
    if commit.category == CommitCategory::Docs {
        return true;
    }

    // Fallback: check actual file changes
    let files = match get_commit_files(path, &commit.hash) {
        Ok(f) => f,
        Err(_) => return false,
    };

    // Empty file list shouldn't count as docs-only
    if files.is_empty() {
        return false;
    }

    // All files must be docs files
    files.iter().all(|f| is_docs_file(f))
}

/// Categorize commits into code vs docs-only.
pub fn categorize_commits(path: &str, commits: &[CommitInfo]) -> CommitCounts {
    let mut counts = CommitCounts {
        total: commits.len() as u32,
        code: 0,
        docs_only: 0,
    };

    for commit in commits {
        if is_docs_only_commit(path, commit) {
            counts.docs_only += 1;
        } else {
            counts.code += 1;
        }
    }

    counts
}

/// Recommend minimum semver bump required by commits in a release range.
///
/// Each category's floor comes from [`CommitCategory::bump`].
pub fn recommended_bump_from_commits(commits: &[CommitInfo]) -> Option<SemverBump> {
    let mut recommended: Option<SemverBump> = None;

    for commit in commits {
        let Some(bump) = commit.category.bump() else {
            continue;
        };

        recommended = match recommended {
            None => Some(bump),
            Some(existing) if bump.rank() > existing.rank() => Some(bump),
            Some(existing) => Some(existing),
        };
    }

    recommended
}

/// Apply the component's dependency-lock exception to conventional release bumps.
/// `chore(deps)` is patch-level only when it changes a declared stack lock.
/// Lock paths are relative to the component, including in monorepos.
pub fn recommended_release_bump(
    component: &crate::component::Component,
    commits: &[CommitInfo],
) -> Result<Option<SemverBump>> {
    let conventional = recommended_bump_from_commits(commits);
    if conventional.is_some() {
        return Ok(conventional);
    }
    let locks: Vec<_> = component
        .dependency_stack
        .iter()
        .filter_map(|edge| edge.lock.as_ref())
        .map(|lock| Path::new(&lock.path))
        .collect();
    if locks.is_empty() {
        return Ok(None);
    }
    for commit in commits {
        if commit.category != CommitCategory::Chore || !commit.subject.starts_with("chore(deps):") {
            continue;
        }
        // Include root commits and merge-parent diffs, and avoid Git's quoted
        // filename output. --relative anchors matching at the component root.
        let files = command::run_in(
            &component.local_path,
            "git",
            &[
                "diff-tree",
                "--root",
                "-m",
                "--no-commit-id",
                "--name-only",
                "-z",
                "--relative",
                "-r",
                &commit.hash,
            ],
            "git diff-tree dependency locks",
        )?;
        if files
            .split('\0')
            .any(|file| locks.contains(&Path::new(file)))
        {
            return Ok(Some(SemverBump::Patch));
        }
    }
    Ok(None)
}

/// Commit types accepted for authored subjects such as Cook PR titles.
pub const CONVENTIONAL_COMMIT_TYPES: &[&str] = &[
    "feat", "fix", "refactor", "docs", "chore", "test", "perf", "ci", "build",
];

/// Whether `subject` is `type(scope)?!?: message` with a known type and a
/// non-empty message. The type drives the release bump: `feat` is minor,
/// `!` is major, everything else is patch.
pub fn is_conventional_subject(subject: &str) -> bool {
    let Some((prefix, message)) = subject.split_once(": ") else {
        return false;
    };
    let kind = prefix.strip_suffix('!').unwrap_or(prefix);
    let kind = kind.split_once('(').map_or(kind, |(kind, _)| kind);
    !message.trim().is_empty()
        && is_conventional_prefix(prefix)
        && CONVENTIONAL_COMMIT_TYPES.contains(&kind)
}

/// Strip conventional commit prefix from a subject line.
/// "feat: Add new feature" -> "Add new feature"
/// "fix(scope): Fix bug" -> "Fix bug"
pub fn strip_conventional_prefix(subject: &str) -> &str {
    // Pattern: type(scope)?!?: message
    // The type is a short alphanumeric word (feat, fix, test, chore, ...).
    // The optional scope lives inside parentheses and may contain arbitrary
    // punctuation (e.g. `agent-task`, `feat/scope`, `#741`, `a.b`), so it must
    // not be validated against the same narrow character set as the type.
    if let Some(pos) = subject.find(": ") {
        if is_conventional_prefix(&subject[..pos]) {
            return &subject[pos + 2..];
        }
    }
    subject
}

/// Returns true when `prefix` (the text before the first `": "`) is a
/// conventional-commit prefix of the form `type`, `type!`, `type(scope)`, or
/// `type(scope)!`. The scope is accepted verbatim so hyphenated, slashed, or
/// issue-number scopes survive.
fn is_conventional_prefix(prefix: &str) -> bool {
    // Strip a trailing breaking-change `!`.
    let prefix = prefix.strip_suffix('!').unwrap_or(prefix);

    // Split off an optional `(scope)` suffix; the scope itself is not validated.
    let type_part = match prefix.strip_suffix(')') {
        Some(head) => match head.split_once('(') {
            // Reject an empty scope like `feat():`.
            Some((type_part, scope)) if !scope.is_empty() => type_part,
            _ => return false,
        },
        None => prefix,
    };

    // The type must be a non-empty alphabetic word (feat, fix, test, chore, ...).
    !type_part.is_empty() && type_part.chars().all(|c| c.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use homeboy_test_support::git::run as git;

    fn init_repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().to_string_lossy().to_string();
        git(&path, &["init", "-q", "-b", "main"]);
        git(&path, &["config", "user.email", "test@test.com"]);
        git(&path, &["config", "user.name", "Test"]);
        commit_file(&dir, &path, "README.md", "initial\n", "chore: initial");

        (dir, path)
    }

    fn commit_file(
        dir: &tempfile::TempDir,
        path: &str,
        file_name: &str,
        contents: &str,
        message: &str,
    ) {
        fs::write(dir.path().join(file_name), contents).expect("write fixture file");
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", message]);
    }

    #[test]
    fn release_dependency_lock_chore_bump() {
        for (subject, file, expected) in [
            (
                "chore(deps): refresh dependency stack (#42)",
                "deps.lock",
                Some(SemverBump::Patch),
            ),
            ("chore(deps): refresh dependency stack", "other.txt", None),
            ("chore: refresh dependency stack", "deps.lock", None),
        ] {
            let (dir, path) = init_repo();
            commit_file(&dir, &path, file, "updated", subject);
            let component: crate::component::Component =
                serde_json::from_value(serde_json::json!({
                    "id": "consumer",
                    "local_path": path,
                    "release": {"refresh_dependencies": true},
                    "dependency_stack": [{
                        "upstream": "engine", "downstream": "consumer", "package": "engine",
                        "lock": {"kind": "version-file", "path": "deps.lock"}
                    }]
                }))
                .expect("component");
            let commit = CommitInfo {
                hash: "HEAD".to_string(),
                subject: subject.to_string(),
                category: parse_conventional_commit(subject),
            };
            assert_eq!(
                recommended_release_bump(&component, &[commit]).unwrap(),
                expected,
                "{subject}: {file}"
            );
        }
    }

    #[test]
    fn classify_commit_parses_conventional_headers() {
        use CommitCategory::*;
        use SemverBump::{Major, Minor, Patch};
        for (kind, category, bump) in [
            ("feat", Feature, Some(Minor)),
            ("fix", Fix, Some(Patch)),
            ("perf", Perf, Some(Patch)),
            ("refactor", Refactor, Some(Patch)),
            ("revert", Revert, Some(Patch)),
            ("docs", Docs, None),
            ("chore", Chore, None),
            ("test", Test, None),
            ("ci", Ci, None),
            ("build", Build, None),
            ("style", Style, None),
        ] {
            for subject in [format!("{kind}: x"), format!("{kind}(scope): x")] {
                assert_eq!(parse_conventional_commit(&subject), category, "{subject}");
                assert_eq!(category.bump(), bump, "{subject}");
            }
            for subject in [format!("{kind}!: x"), format!("{kind}(scope)!: x")] {
                assert_eq!(parse_conventional_commit(&subject), Breaking, "{subject}");
            }
        }
        assert_eq!(Breaking.bump(), Some(Major));

        for (subject, expected) in [
            ("Fixture matrix: x", Other),
            ("Features list", Other),
            ("fixup: x", Other),
            ("Random commit message", Other),
            ("BREAKING CHANGE: Something big", Breaking),
            ("Merge pull request #45 from feature-branch", Merge),
            ("Merge branch 'main' into feature", Merge),
            ("Merge remote-tracking branch 'origin/main'", Merge),
            ("Merge origin/main into feature-branch", Merge),
            ("v0.2.3", Release),
            ("1.0", Release),
            ("Bump version to 0.2.2 and add error logging", Release),
            ("version bump to 0.2.1", Release),
            ("Version 0.4.0", Release),
            ("release: v0.2.3", Release),
            ("release v0.4.0", Release),
            ("chore(release): v1.0.0", Release),
        ] {
            assert_eq!(parse_conventional_commit(subject), expected, "{subject}");
        }
        assert_eq!(Other.bump(), Some(Patch));
    }

    #[test]
    fn strip_conventional_prefix_removes_only_valid_prefixes() {
        for (subject, expected) in [
            ("feat: Add feature", "Add feature"),
            ("fix(shell): Fix escaping", "Fix escaping"),
            (
                "feat(#741): delete AgentType class",
                "delete AgentType class",
            ),
            (
                "feat(agent-task): surface local cook provider execution in logs",
                "surface local cook provider execution in logs",
            ),
            (
                "fix(lab/runner): converge stale daemon",
                "converge stale daemon",
            ),
            ("chore(a.b): tidy", "tidy"),
            ("feat!: drop legacy API", "drop legacy API"),
            ("feat(agent-task)!: drop legacy API", "drop legacy API"),
            ("feat(): weird", "feat(): weird"),
            (
                "Reverted the change: because reasons",
                "Reverted the change: because reasons",
            ),
            ("Regular commit message", "Regular commit message"),
        ] {
            assert_eq!(strip_conventional_prefix(subject), expected, "{subject}");
        }
    }

    #[test]
    fn is_docs_file_matches_markdown_and_docs_directories_only() {
        for (path, expected) in [
            ("README.md", true),
            ("path/to/file.md", true),
            ("docs/api/reference.md", true),
            ("src/docs/readme.txt", true),
            ("src/main.rs", false),
            ("lib/extension.js", false),
            ("Cargo.toml", false),
            ("src/component.tsx", false),
        ] {
            assert_eq!(is_docs_file(path), expected, "{path}");
        }
    }

    #[test]
    fn recommended_bump_takes_highest_releasable_category() {
        let commits = |subjects: &[&str]| -> Vec<CommitInfo> {
            subjects
                .iter()
                .map(|subject| CommitInfo {
                    hash: "a1".to_string(),
                    subject: subject.to_string(),
                    category: parse_conventional_commit(subject),
                })
                .collect()
        };
        for (subjects, expected) in [
            (
                vec!["fix: a", "feat: b", "feat!: c"],
                Some(SemverBump::Major),
            ),
            (vec!["refactor: a", "docs: b"], Some(SemverBump::Patch)),
            (vec!["test: a", "ci(gate): b", "test(x): c"], None),
            (vec!["Fixture matrix: a", "ci: b"], Some(SemverBump::Patch)),
        ] {
            assert_eq!(
                recommended_bump_from_commits(&commits(&subjects)),
                expected,
                "{subjects:?}"
            );
        }
    }

    #[test]
    fn latest_tag_ignores_channel_and_describe_shaped_tags() {
        let (dir, path) = init_repo();
        git(&path, &["tag", "v2.1.1"]);
        commit_file(&dir, &path, "one.txt", "one\n", "fix: one");
        git(&path, &["tag", "v2.1.1-1-gabc1234"]);
        commit_file(&dir, &path, "two.txt", "two\n", "fix: two");
        git(&path, &["tag", "v2"]);

        assert_eq!(get_latest_tag(&path).unwrap(), Some("v2.1.1".to_string()));
        assert!(exact_release_version_from_tag("v2.1.1-1-gabc1234", None).is_none());
    }

    #[test]
    fn classify_commit_breaking_change_in_body() {
        // BREAKING CHANGE: in commit body should be detected even with a non-breaking subject
        assert_eq!(
            classify_commit(
                "feat: refactor handler API",
                Some("BREAKING CHANGE: Handler subclasses removed"),
                None
            ),
            CommitCategory::Breaking
        );

        // BREAKING-CHANGE: (hyphenated form per conventional commits spec)
        assert_eq!(
            classify_commit(
                "feat: update config format",
                Some("BREAKING-CHANGE: old config format no longer supported"),
                None
            ),
            CommitCategory::Breaking
        );

        // Case insensitive in body
        assert_eq!(
            classify_commit(
                "feat: migrate API",
                Some("breaking change: removed deprecated endpoints"),
                None
            ),
            CommitCategory::Breaking
        );

        // Body without breaking change — should use subject classification
        assert_eq!(
            classify_commit(
                "feat: add new feature",
                Some("This is a regular body with no breaking changes"),
                None
            ),
            CommitCategory::Feature
        );

        // No body — should work like parse_conventional_commit
        assert_eq!(
            classify_commit("feat: add feature", None, None),
            CommitCategory::Feature
        );
    }

    #[test]
    fn package_scope_exclude_does_not_hide_releasable_commits() {
        // A compiled-source tree excluded from package completeness must still
        // count toward releasable commits (homeboy#15088).
        let (dir, path) = init_repo();
        git(&path, &["tag", "v1.0.0"]);
        fs::create_dir_all(dir.path().join("blocks")).expect("blocks dir");
        commit_file(
            &dir,
            &path,
            "blocks/render.php",
            "<?php\n",
            "fix: block template",
        );

        let component = Component {
            id: "plugin".to_string(),
            local_path: path.clone(),
            scopes: Some(crate::component::ScopeConfig {
                package: Some(crate::component::CommandScopeConfig {
                    include: Vec::new(),
                    exclude: vec!["blocks/**".to_string()],
                }),
                ..Default::default()
            }),
            ..Component::default()
        };
        let commits = get_component_changes_since_tag(&component, Some("v1.0.0")).expect("changes");
        assert_eq!(commits.len(), 1, "package exclude must not hide the fix");
        assert_eq!(commits[0].subject, "fix: block template");

        // The legacy release exclude still hides it (unchanged behaviour).
        let legacy = Component {
            scopes: Some(crate::component::ScopeConfig {
                release: Some(crate::component::CommandScopeConfig {
                    include: Vec::new(),
                    exclude: vec!["blocks/**".to_string()],
                }),
                ..Default::default()
            }),
            ..component
        };
        let commits = get_component_changes_since_tag(&legacy, Some("v1.0.0")).expect("changes");
        assert!(
            commits.is_empty(),
            "release exclude keeps its existing meaning"
        );
    }

    #[test]
    fn scoped_breaking_commit_only_breaks_the_component_it_names() {
        // homeboy#20796: `feat(blog)!:` touched a sibling plugin and held its
        // release with major-requires-flag.
        let dir = tempfile::TempDir::new().expect("tempdir");
        let root = dir.path().join("extrachill");
        let blog = root.join("plugins/extrachill-blog");
        let artist = root.join("plugins/extrachill-artist-platform");
        fs::create_dir_all(&blog).expect("blog dir");
        fs::create_dir_all(&artist).expect("artist dir");
        let path = root.to_string_lossy().to_string();
        git(&path, &["init", "-q", "-b", "main"]);
        git(&path, &["config", "user.email", "test@test.com"]);
        git(&path, &["config", "user.name", "Test"]);
        fs::write(blog.join("blog.php"), "<?php\n").unwrap();
        fs::write(artist.join("homepage.php"), "<?php\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "chore: initial"]);
        git(&path, &["tag", "v1.0.0"]);
        fs::write(blog.join("blog.php"), "<?php // removed\n").unwrap();
        fs::write(artist.join("homepage.php"), "<?php // trimmed\n").unwrap();
        git(&path, &["add", "."]);
        git(
            &path,
            &[
                "commit",
                "-q",
                "-m",
                "feat(blog)!: remove Artist Dispatch (#1960)",
            ],
        );

        let category_for = |id: &str, dir: &Path| {
            let component = Component {
                id: id.to_string(),
                local_path: dir.to_string_lossy().to_string(),
                ..Component::default()
            };
            let commits =
                get_component_changes_since_tag(&component, Some("v1.0.0")).expect("changes");
            assert_eq!(commits.len(), 1);
            commits[0].category.clone()
        };
        assert_eq!(
            category_for("extrachill-artist-platform", &artist),
            CommitCategory::Feature
        );
        assert_eq!(
            category_for("extrachill-blog", &blog),
            CommitCategory::Breaking
        );
    }

    #[test]
    fn scoped_breaking_classification_for_monorepo_component() {
        let names = vec!["blog".to_string(), "extrachill-blog".to_string()];
        let names = Some(names.as_slice());
        // Comma-separated scope with a match (case and `_` normalised).
        assert_eq!(
            classify_commit("feat(events, Extrachill_Blog)!: drop API", None, names),
            CommitCategory::Breaking
        );
        // Comma-separated scope with no match: classified by type.
        assert_eq!(
            classify_commit("fix(events,network)!: drop API", None, names),
            CommitCategory::Fix
        );
        // Unscoped `!` stays breaking.
        assert_eq!(
            classify_commit("feat!: drop API", None, names),
            CommitCategory::Breaking
        );
        // A footer stays breaking even when the scope names a sibling.
        assert_eq!(
            classify_commit(
                "feat(events)!: drop API",
                Some("BREAKING CHANGE: events API removed"),
                names
            ),
            CommitCategory::Breaking
        );
        // Single-component classification ignores the scope.
        assert_eq!(
            classify_commit("feat(events)!: drop API", None, None),
            CommitCategory::Breaking
        );
    }

    #[test]
    fn parse_commit_records_with_body() {
        // Simulate git log output with field/record separators
        let raw = format!(
            "abc123{}feat: add feature{}Some body text{}def456{}fix: bug fix{}{}ghi789{}refactor: big change{}BREAKING CHANGE: removed old API{}",
            FIELD_SEP, FIELD_SEP, RECORD_SEP,
            FIELD_SEP, FIELD_SEP, RECORD_SEP,
            FIELD_SEP, FIELD_SEP, RECORD_SEP,
        );

        let commits = parse_commit_records(&raw, None);
        assert_eq!(commits.len(), 3);

        assert_eq!(commits[0].hash, "abc123");
        assert_eq!(commits[0].subject, "feat: add feature");
        assert_eq!(commits[0].category, CommitCategory::Feature);

        assert_eq!(commits[1].hash, "def456");
        assert_eq!(commits[1].subject, "fix: bug fix");
        assert_eq!(commits[1].category, CommitCategory::Fix);

        // This one has BREAKING CHANGE in the body
        assert_eq!(commits[2].hash, "ghi789");
        assert_eq!(commits[2].subject, "refactor: big change");
        assert_eq!(commits[2].category, CommitCategory::Breaking);
    }

    #[test]
    fn is_conventional_subject_requires_known_type_and_message() {
        for (subject, expected) in [
            ("feat(release): add serial release mode", true),
            ("fix(agent-task)!: drop legacy reader", true),
            ("refactor: simplify signatures", true),
            ("Add serial release mode", false),
            ("Fix Cook classification", false),
            ("wip: half done", false),
            ("feat(): empty scope", false),
            ("feat:   ", false),
        ] {
            assert_eq!(is_conventional_subject(subject), expected, "{subject}");
        }
    }

    #[test]
    fn version_readers_ignore_sibling_releases() {
        use homeboy_test_support::git::{commit_file, repo};
        let repo = repo();
        let path = repo.path().to_str().unwrap();
        commit_file(repo.path(), "VERSION", "1", "release: v1.0.0");
        let legacy = find_version_release_commit_with_prefix(path, "1.0.0", Some("events"))
            .unwrap()
            .unwrap();
        commit_file(repo.path(), "VERSION", "2", "release(events): v1.0.0");
        let owned = find_version_release_commit_with_prefix(path, "1.0.0", Some("events"))
            .unwrap()
            .unwrap();
        assert_ne!(owned, legacy);
        commit_file(repo.path(), "VERSION", "3", "release(other): v1.0.0");
        assert_eq!(
            find_version_commit_with_prefix(path, Some("events")).unwrap(),
            Some(owned.clone())
        );
        assert_eq!(
            find_version_release_commit_with_prefix(path, "1.0.0", Some("events")).unwrap(),
            Some(owned)
        );
        assert_eq!(find_version_commit(path).unwrap(), Some(legacy));
    }

    #[test]
    fn scoped_release_subjects_are_owned_and_backward_compatible() {
        assert_eq!(
            release_commit_subject("1.2.3", Some("events")),
            "release(events): v1.2.3"
        );
        assert_eq!(release_commit_subject("1.2.3", None), "release: v1.2.3");
        for prefix in [None, Some("events")] {
            assert!(matches_release_subject(
                "release: v1.2.3",
                Some("1.2.3"),
                prefix
            ));
            assert!(!matches_release_subject(
                "release(other): v1.2.3",
                Some("1.2.3"),
                prefix
            ));
        }
        assert!(matches_release_subject(
            "release(events): v1.2.3",
            Some("1.2.3"),
            Some("events")
        ));
        assert!(!matches_release_subject(
            "release(events): v1.2.4",
            Some("1.2.3"),
            Some("events")
        ));
        assert_eq!(
            parse_conventional_commit("release(events): v1.2.3"),
            CommitCategory::Release
        );
    }

    #[test]
    fn combined_release_commits_belong_to_every_listed_component_only() {
        use crate::git::{combined_release_message, CombinedRelease};
        use homeboy_test_support::git::{commit_file, output, repo};
        let releases = |ids: &[&str]| -> Vec<CombinedRelease> {
            ids.iter()
                .map(|id| CombinedRelease {
                    component_id: id.to_string(),
                    version: "0.97.0".to_string(),
                    // `site` is the repository root component.
                    tag: if *id == "site" {
                        "v0.97.0".to_string()
                    } else {
                        format!("{id}-v0.97.0")
                    },
                })
                .collect()
        };
        let short = combined_release_message(&releases(&["venues", "site"]));
        assert_eq!(
            short,
            "release: venues v0.97.0, site v0.97.0\n\n\
             - venues v0.97.0 (venues-v0.97.0)\n- site v0.97.0 (v0.97.0)"
        );
        let ids: Vec<String> = (0..9).map(|n| format!("component-{n}")).collect();
        let mut many: Vec<&str> = ids.iter().map(String::as_str).collect();
        many.push("site");
        let long = combined_release_message(&releases(&many));
        assert_eq!(
            long.lines().next(),
            Some("release: component-0 v0.97.0, component-1 v0.97.0 and 8 more")
        );

        for (message, owner) in [(&short, "venues"), (&long, "component-8")] {
            let subject = message.lines().next().unwrap();
            assert_eq!(parse_conventional_commit(subject), CommitCategory::Release);
            // A combined commit is never one component's own commit to amend.
            assert!(!matches_release_subject(subject, None, Some(owner)));
            for (version, prefix, expected) in [
                (None, Some(owner), true),
                (Some("0.97.0"), Some(owner), true),
                (Some("0.97.1"), Some(owner), false),
                (Some("0.97.0"), None, true),
                (None, Some("other"), false),
            ] {
                assert_eq!(
                    matches_release_message(message, version, prefix),
                    expected,
                    "{subject}: {version:?} {prefix:?}"
                );
            }
        }

        let repo = repo();
        let path = repo.path().to_str().unwrap();
        commit_file(repo.path(), "VERSION", "1", &long);
        let head = output(repo.path(), &["rev-parse", "--short", "HEAD"])
            .trim()
            .to_string();
        commit_file(repo.path(), "VERSION", "2", "fix: later work");
        for prefix in [Some("component-8"), None] {
            assert_eq!(
                find_version_release_commit_with_prefix(path, "0.97.0", prefix).unwrap(),
                Some(head.clone())
            );
            assert_eq!(
                find_version_commit_with_prefix(path, prefix).unwrap(),
                Some(head.clone())
            );
        }
        assert_eq!(
            find_version_commit_with_prefix(path, Some("other")).unwrap(),
            None
        );
    }

    #[test]
    fn latest_tag_with_prefix_ignores_other_prefixes_and_channel_tags() {
        let (dir, path) = init_repo();
        git(&path, &["tag", "wordpress-v1.4.0"]);
        git(&path, &["tag", "api-v9.9.9"]);
        commit_file(
            &dir,
            &path,
            "component.txt",
            "component\n",
            "fix: component",
        );
        git(&path, &["tag", "wordpress-v2"]);

        assert_eq!(
            get_latest_tag_with_prefix(&path, Some("wordpress")).unwrap(),
            Some("wordpress-v1.4.0".to_string())
        );
    }

    #[test]
    fn remote_release_coordinates_peel_annotated_tags_and_choose_latest_stable() {
        let (dir, path) = init_repo();
        let remote = tempfile::tempdir().expect("remote tempdir");
        git(remote.path().to_str().unwrap(), &["init", "--bare", "-q"]);
        git(
            &path,
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        git(&path, &["tag", "figma-transformer-v1.2.3"]);
        commit_file(&dir, &path, "next.txt", "next\n", "fix: next");
        git(
            &path,
            &["tag", "-a", "figma-transformer-v1.10.0", "-m", "release"],
        );
        git(&path, &["tag", "figma-transformer-v2.0.0-rc.1"]);
        git(&path, &["tag", "other-v9.9.9"]);
        git(&path, &["push", "origin", "--tags"]);

        let expected = crate::git::get_head_commit(&path).unwrap();
        let coordinate = get_latest_remote_release_with_prefix(
            remote.path().to_str().unwrap(),
            Some("figma-transformer"),
            Duration::from_secs(5),
        )
        .unwrap()
        .expect("stable release coordinate");

        assert_eq!(coordinate.version, "1.10.0");
        assert_eq!(coordinate.tag, "figma-transformer-v1.10.0");
        assert_eq!(coordinate.commit, expected);
    }

    #[test]
    fn remote_release_coordinates_distinguish_no_match_from_remote_failure() {
        assert!(get_latest_remote_release_with_prefix(
            "file:///tmp/does-not-exist-homeboy-release-coordinate",
            Some("component"),
            Duration::from_secs(5),
        )
        .is_err());

        let (_dir, path) = init_repo();
        let remote = tempfile::tempdir().expect("remote tempdir");
        git(remote.path().to_str().unwrap(), &["init", "--bare", "-q"]);
        git(
            &path,
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
        );
        git(&path, &["tag", "unrelated-v1.0.0"]);
        git(&path, &["push", "origin", "--tags"]);

        assert_eq!(
            get_latest_remote_release_with_prefix(
                remote.path().to_str().unwrap(),
                Some("component"),
                Duration::from_secs(5),
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn previous_tag_before_current_respects_component_prefix() {
        let (dir, path) = init_repo();
        git(&path, &["tag", "module-v1.0.0"]);
        git(&path, &["tag", "api-v9.9.9"]);
        commit_file(&dir, &path, "one.txt", "one\n", "fix: one");
        git(&path, &["tag", "module-v1.1.0"]);
        commit_file(&dir, &path, "two.txt", "two\n", "fix: two");
        git(&path, &["tag", "module-v1.2.0"]);

        assert_eq!(
            get_previous_tag_before_with_prefix(&path, "module-v1.2.0", Some("module")).unwrap(),
            Some("module-v1.1.0".to_string())
        );
    }

    #[test]
    fn extract_version_from_component_prefixed_tag() {
        assert_eq!(
            extract_version_from_tag("wordpress-v1.2.3"),
            Some("1.2.3".to_string())
        );
        assert_eq!(
            extract_version_from_tag("github-v0.5.0"),
            Some("0.5.0".to_string())
        );
        // Standard tags still work
        assert_eq!(
            extract_version_from_tag("v1.0.0"),
            Some("1.0.0".to_string())
        );
    }
}
