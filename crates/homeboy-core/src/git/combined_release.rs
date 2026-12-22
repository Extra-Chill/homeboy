//! The message of one release commit that covers several components (#20998).
//!
//! The subject names the released versions for people and may be shortened. The
//! body lists every component with its tag, and is what readers match against.

use std::sync::LazyLock;

use regex::Regex;

/// Subjects stay within the width Git hosts show without truncation.
const MAX_SUBJECT_LEN: usize = 72;

/// One component version in a combined release commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CombinedRelease {
    pub component_id: String,
    pub version: String,
    pub tag: String,
}

/// Format the commit message for two or more releases.
pub fn combined_release_message(releases: &[CombinedRelease]) -> String {
    let labels: Vec<String> = releases
        .iter()
        .map(|release| format!("{} v{}", release.component_id, release.version))
        .collect();
    let subject = (1..=labels.len())
        .rev()
        .map(|shown| {
            let listed = labels[..shown].join(", ");
            match labels.len() - shown {
                0 => format!("release: {listed}"),
                hidden => format!("release: {listed} and {hidden} more"),
            }
        })
        .find(|subject| subject.chars().count() <= MAX_SUBJECT_LEN)
        .unwrap_or_else(|| {
            let first = labels.first().map(String::as_str).unwrap_or_default();
            format!("release: {first} and {} more", labels.len() - 1)
        });
    let body: Vec<String> = releases
        .iter()
        .zip(&labels)
        .map(|(release, label)| format!("- {label} ({})", release.tag))
        .collect();
    format!("{subject}\n\n{}", body.join("\n"))
}

static COMBINED_SUBJECT_RE: LazyLock<Regex> = LazyLock::new(|| {
    let release = r"\S+ v\d+\.\d+\.\d+[^\s,]*";
    Regex::new(&format!(
        r"(?i)^release: {release}(?:(?:, {release})+(?: and \d+ more)?| and \d+ more)$"
    ))
    .expect("Invalid regex")
});

pub(super) fn is_combined_release_subject(subject: &str) -> bool {
    COMBINED_SUBJECT_RE.is_match(subject.trim())
}

/// Whether a combined release commit released the component that owns `prefix`,
/// optionally at an exact version.
pub(super) fn combined_release_covers(
    message: &str,
    version: Option<&str>,
    prefix: Option<&str>,
) -> bool {
    let mut lines = message.trim().lines();
    if !lines.next().is_some_and(is_combined_release_subject) {
        return false;
    }
    lines
        .filter_map(|line| {
            let (label, tag) = line
                .strip_prefix("- ")?
                .trim_end()
                .strip_suffix(')')?
                .rsplit_once(" (")?;
            Some((label.rsplit_once(" v")?.1, tag))
        })
        .any(|(released, tag)| {
            let owned = match prefix {
                Some(prefix) => tag == format!("{prefix}-v{released}"),
                None => tag == format!("v{released}"),
            };
            owned && version.is_none_or(|version| version == released)
        })
}
