//! released — structured entries of finalized (versioned) changelog sections.
//!
//! Reads the same Keep-a-Changelog shape the writer produces: `## [X.Y.Z] -
//! date` headings, `### Added`-style subsections, and `-`/`*` bullets.

use serde::{Deserialize, Serialize};

use homeboy_core::error::{Error, Result};

use super::find_section_end;
use super::normalize_heading_label::extract_version_from_heading;

/// Entry type used for bullets that appear before any `###` subsection.
const UNCATEGORIZED_TYPE: &str = "Other";

/// One bullet from a finalized changelog section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangelogEntry {
    pub version: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

fn parse_version(value: &str, field: &str) -> Result<semver::Version> {
    semver::Version::parse(value.trim().trim_start_matches('v')).map_err(|error| {
        Error::validation_invalid_argument(
            field,
            format!("'{value}' is not a semantic version: {error}"),
            None,
            None,
        )
    })
}

/// Every entry of every finalized section, grouped by section in file order.
fn released_sections(content: &str) -> Vec<(semver::Version, Vec<ChangelogEntry>)> {
    let lines: Vec<&str> = content.lines().collect();
    let mut sections = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim();
        let Some(label) = trimmed.strip_prefix("## ") else {
            index += 1;
            continue;
        };
        let end = find_section_end(&lines, index);
        let parsed = extract_version_from_heading(label.trim())
            .and_then(|version| Some((semver::Version::parse(&version).ok()?, version)));
        if let Some((semver, version)) = parsed {
            let mut entry_type = UNCATEGORIZED_TYPE.to_string();
            let mut entries: Vec<ChangelogEntry> = Vec::new();
            let mut subsection_start = 0;
            for raw_line in &lines[index + 1..end] {
                let line = raw_line.trim();
                if let Some(subsection) = line.strip_prefix("### ") {
                    entry_type = subsection.trim().to_string();
                    subsection_start = entries.len();
                } else if let Some(text) = line.strip_prefix("- ").or(line.strip_prefix("* ")) {
                    let text = text.trim().to_string();
                    if raw_line.starts_with(char::is_whitespace) {
                        if let Some(parent) = entries[subsection_start..].last_mut() {
                            parent.details.push(text);
                            continue;
                        }
                    }
                    entries.push(ChangelogEntry {
                        version: version.clone(),
                        entry_type: entry_type.clone(),
                        text,
                        details: Vec::new(),
                    });
                }
            }
            sections.push((semver, entries));
        }
        index = end;
    }
    sections
}

/// Entries for versions in the half-open range `(since, until]`, newest first.
///
/// `since: None` starts from the oldest section; `until: None` includes the
/// newest. Versions are compared semantically, so a `since` version with no
/// section of its own and versions skipped between releases select correctly.
pub fn entries_in_range(
    content: &str,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<Vec<ChangelogEntry>> {
    let since = since.map(|v| parse_version(v, "since")).transpose()?;
    let until = until.map(|v| parse_version(v, "until")).transpose()?;
    let mut sections: Vec<_> = released_sections(content)
        .into_iter()
        .filter(|(version, _)| since.as_ref().is_none_or(|since| version > since))
        .filter(|(version, _)| until.as_ref().is_none_or(|until| version <= until))
        .collect();
    sections.sort_by(|(a, _), (b, _)| b.cmp(a));
    Ok(sections
        .into_iter()
        .flat_map(|(_, entries)| entries)
        .collect())
}

/// Render entries as Keep-a-Changelog markdown, one section per version.
pub fn render_entries_markdown(entries: &[ChangelogEntry]) -> String {
    let mut out = String::new();
    let mut current: Option<(&str, &str)> = None;
    for entry in entries {
        if current.map(|(version, _)| version) != Some(entry.version.as_str()) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("## [{}]\n", entry.version));
            current = None;
        }
        if current.map(|(_, kind)| kind) != Some(entry.entry_type.as_str()) {
            out.push_str(&format!("### {}\n", entry.entry_type));
        }
        out.push_str(&format!("- {}\n", entry.text));
        for detail in &entry.details {
            out.push_str(&format!("  - {detail}\n"));
        }
        current = Some((&entry.version, &entry.entry_type));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANGELOG: &str = "# Changelog\n\n## Unreleased\n\n- pending work\n\n\
## [0.174.0] - 2026-12-09\n### Added\n- classify TicketWeb venues\n### Fixed\n- tolerate empty feeds\n\n\
## [0.173.1] - 2026-12-09\n### Fixed\n- reject tracker emails\n\n\
## [0.173.0] - 2026-12-08\n### Changed\n- rename importer\n\n\
## [0.172.11] - 2026-12-01\n### Fixed\n- older fix\n";

    const NESTED_CHANGELOG: &str = concat!(
        "## [1.2.0]\n",
        "### Changed\n",
        "- Update homeboy to 0.554.21\n",
        "  - recover Cooks whose controller daemon stopped with the job active\n",
        "  - accept object-cache checkouts when snapshots exclude .git\n",
    );

    fn versions(entries: &[ChangelogEntry]) -> Vec<(&str, &str, &str)> {
        entries
            .iter()
            .map(|e| (e.version.as_str(), e.entry_type.as_str(), e.text.as_str()))
            .collect()
    }

    #[test]
    fn range_is_half_open_newest_first_and_spans_skipped_versions() {
        let entries = entries_in_range(CHANGELOG, Some("0.172.11"), Some("0.174.0")).unwrap();
        assert_eq!(
            versions(&entries),
            vec![
                ("0.174.0", "Added", "classify TicketWeb venues"),
                ("0.174.0", "Fixed", "tolerate empty feeds"),
                ("0.173.1", "Fixed", "reject tracker emails"),
                ("0.173.0", "Changed", "rename importer"),
            ]
        );
    }

    #[test]
    fn since_version_without_its_own_section_selects_by_semver() {
        // 0.172.12 was never released, so it has no section of its own.
        let entries = entries_in_range(CHANGELOG, Some("v0.172.12"), Some("0.173.0")).unwrap();
        assert_eq!(
            versions(&entries),
            vec![("0.173.0", "Changed", "rename importer")]
        );
        let entries = entries_in_range(CHANGELOG, Some("0.173.0"), None).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|e| e.version != "0.173.0"));
    }

    #[test]
    fn invalid_range_version_is_an_error_and_empty_range_is_empty() {
        assert!(entries_in_range(CHANGELOG, Some("not-a-version"), None).is_err());
        assert!(
            entries_in_range(CHANGELOG, Some("0.174.0"), Some("0.174.0"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn range_keeps_nested_bullets_as_ordered_details() {
        let entries = entries_in_range(NESTED_CHANGELOG, Some("1.1.0"), Some("1.2.0")).unwrap();
        assert_eq!(
            versions(&entries),
            vec![("1.2.0", "Changed", "Update homeboy to 0.554.21")]
        );
        assert_eq!(
            serde_json::to_value(&entries[0]).unwrap(),
            serde_json::json!({
                "version": "1.2.0",
                "type": "Changed",
                "text": "Update homeboy to 0.554.21",
                "details": [
                    "recover Cooks whose controller daemon stopped with the job active",
                    "accept object-cache checkouts when snapshots exclude .git"
                ]
            })
        );
    }

    #[test]
    fn markdown_round_trips_nested_bullets() {
        let entries = entries_in_range(NESTED_CHANGELOG, None, None).unwrap();
        let markdown = render_entries_markdown(&entries);
        assert_eq!(markdown, NESTED_CHANGELOG);
        assert_eq!(entries_in_range(&markdown, None, None).unwrap(), entries);
    }

    #[test]
    fn indented_bullet_without_a_parent_in_its_subsection_is_top_level() {
        let changelog =
            "## [1.2.0]\n### Added\n- feature\n### Fixed\n  * fix\n\t*  detail  \n* another fix\n";
        let entries = entries_in_range(changelog, None, None).unwrap();
        assert_eq!(
            versions(&entries),
            vec![
                ("1.2.0", "Added", "feature"),
                ("1.2.0", "Fixed", "fix"),
                ("1.2.0", "Fixed", "another fix"),
            ]
        );
        assert_eq!(entries[1].details, ["detail"]);
        assert!(entries[0].details.is_empty());
        assert!(entries[2].details.is_empty());
    }

    #[test]
    fn entries_without_details_keep_their_json_shape() {
        let json = serde_json::json!({"version": "1.2.0", "type": "Fixed", "text": "fix"});
        let entry: ChangelogEntry = serde_json::from_value(json.clone()).unwrap();
        assert!(entry.details.is_empty());
        assert_eq!(serde_json::to_value(entry).unwrap(), json);
    }

    #[test]
    fn markdown_rendering_groups_by_version_and_type() {
        let entries = entries_in_range(CHANGELOG, Some("0.173.0"), None).unwrap();
        assert_eq!(
            render_entries_markdown(&entries),
            "## [0.174.0]\n### Added\n- classify TicketWeb venues\n### Fixed\n- tolerate empty feeds\n\n## [0.173.1]\n### Fixed\n- reject tracker emails\n"
        );
    }
}
