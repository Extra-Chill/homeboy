//! Shared text normalization and matching primitives.

use homeboy_error::{Error, Result};
use regex::Regex;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::hash::Hash;

const DISPLAY_SHA_LENGTH: usize = 12;

/// First error-looking line and last nonempty line, without repeating a line.
/// When streams are separate, consider stderr first for the cause and prefer
/// its last line over stdout's (there is no total ordering between streams).
pub fn failure_output_summary(stdout: &str, stderr: &str) -> Option<String> {
    let lines = || stderr.lines().chain(stdout.lines()).map(str::trim);
    let first = lines().find(|line| {
        [
            "Error:",
            "error:",
            "FAIL",
            "panicked at",
            "Traceback",
            "fatal:",
        ]
        .iter()
        .any(|pattern| line.contains(pattern))
    });
    let last = stderr
        .lines()
        .rev()
        .chain(stdout.lines().rev())
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let bound = |line| truncate_chars(line, 280, "…");
    Some(match first.filter(|line| *line != last) {
        Some(first) => format!("{} | {}", bound(first), bound(last)),
        None => bound(last),
    })
}

/// Abbreviate a commit SHA for display, never cutting through a UTF-8 character.
pub fn short_sha(sha: &str) -> &str {
    match sha.char_indices().nth(DISPLAY_SHA_LENGTH) {
        Some((end, _)) => &sha[..end],
        None => sha,
    }
}

/// Keep at most `max` Unicode scalar values, appending `suffix` only if cut.
/// The suffix is not included in the character budget.
pub fn truncate_chars(input: &str, max: usize, suffix: &str) -> String {
    match input.char_indices().nth(max) {
        Some((end, _)) => format!("{}{}", &input[..end], suffix),
        None => input.to_string(),
    }
}

/// Truncate on a UTF-8 boundary. The byte budget includes the suffix, which
/// is itself clipped on a character boundary if it cannot fit.
pub fn truncate_bytes(input: &str, max: usize, suffix: &str) -> String {
    if input.len() <= max {
        return input.to_string();
    }
    let suffix = &suffix[..suffix.floor_char_boundary(max)];
    let end = input.floor_char_boundary(max - suffix.len());
    format!("{}{suffix}", &input[..end])
}

/// Like `truncate_chars`, but include the suffix in the character budget.
pub fn truncate_chars_including_suffix(input: &str, max: usize, suffix: &str) -> String {
    if input.char_indices().nth(max).is_none() {
        return input.to_string();
    }
    let suffix = truncate_chars(suffix, max, "");
    truncate_chars(input, max - suffix.chars().count(), &suffix)
}

/// Keep the end of a string, with the same budget contract as `truncate_chars`.
pub fn truncate_tail_chars(input: &str, max: usize, prefix: &str) -> String {
    let count = input.chars().count();
    if count <= max {
        return input.to_string();
    }
    let start = input
        .char_indices()
        .nth(count - max)
        .map_or(input.len(), |(i, _)| i);
    format!("{}{}", prefix, &input[start..])
}

/// Keep a head and a larger tail for diagnostics, reserving room for an omission
/// marker. `max` counts Unicode scalar values, including the marker.
pub fn truncate_middle(input: &str, max: usize) -> String {
    let count = input.chars().count();
    if count <= max {
        return input.to_string();
    }
    let budget = max.saturating_sub(40);
    let head = budget / 3;
    let tail = budget - head;
    let head_end = input
        .char_indices()
        .nth(head)
        .map_or(input.len(), |(i, _)| i);
    let tail_start = input
        .char_indices()
        .nth(count - tail)
        .map_or(input.len(), |(i, _)| i);
    let marker = format!("\n... [{} bytes omitted] ...\n", tail_start - head_end);
    let marker = truncate_chars(&marker, max - budget, "");
    format!("{}{}{}", &input[..head_end], marker, &input[tail_start..])
}

pub(crate) fn normalize_identifier(input: &str) -> String {
    input.trim().to_lowercase()
}

pub fn identifier_eq(a: &str, b: &str) -> bool {
    normalize_identifier(a) == normalize_identifier(b)
}

pub fn normalize_doc_segment(input: &str) -> String {
    input.trim().to_lowercase().replace([' ', '\t'], "-")
}

pub fn cmp_case_insensitive(a: &str, b: &str) -> Ordering {
    a.to_lowercase().cmp(&b.to_lowercase())
}

/// Levenshtein edit distance between two strings.
///
/// Uses space-optimized two-row algorithm (O(n) space instead of O(m*n)).
pub fn levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let a_len = a_chars.len();
    let b_len = b_chars.len();

    if a_len == 0 {
        return b_len;
    }
    if b_len == 0 {
        return a_len;
    }

    let mut prev_row: Vec<usize> = (0..=b_len).collect();
    let mut curr_row: Vec<usize> = vec![0; b_len + 1];

    for (i, a_char) in a_chars.iter().enumerate() {
        curr_row[0] = i + 1;
        for (j, b_char) in b_chars.iter().enumerate() {
            let cost = if a_char == b_char { 0 } else { 1 };
            curr_row[j + 1] = (prev_row[j + 1] + 1)
                .min(curr_row[j] + 1)
                .min(prev_row[j] + cost);
        }
        std::mem::swap(&mut prev_row, &mut curr_row);
    }

    prev_row[b_len]
}

/// Ensure a regex pattern has multiline mode enabled.
pub fn ensure_multiline(pattern: &str) -> String {
    if pattern.contains("(?m)") {
        pattern.to_string()
    } else {
        format!("(?m){}", pattern)
    }
}

/// Extract first match from content using regex pattern with capture group.
pub fn extract_first(content: &str, pattern: &str) -> Option<String> {
    let re = Regex::new(&ensure_multiline(pattern)).ok()?;
    re.captures(content.trim())
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
}

/// Extract all matches from content using regex pattern with capture group.
pub fn extract_all(content: &str, pattern: &str) -> Option<Vec<String>> {
    let re = Regex::new(&ensure_multiline(pattern)).ok()?;
    let matches: Vec<String> = re
        .captures_iter(content.trim())
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_string()))
        .collect();
    Some(matches)
}

/// Replace all matches of capture group with new value.
pub fn replace_all(content: &str, pattern: &str, replacement: &str) -> Option<(String, usize)> {
    let re = Regex::new(&ensure_multiline(pattern)).ok()?;
    let mut count = 0usize;
    let had_trailing_newline = content.ends_with('\n');
    let trimmed = content.trim();

    let replaced = re
        .replace_all(trimmed, |caps: &regex::Captures| {
            count += 1;
            let full_match = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let captured = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            full_match.replacen(captured, replacement, 1)
        })
        .to_string();

    let result = if had_trailing_newline && !replaced.ends_with('\n') {
        format!("{}\n", replaced)
    } else {
        replaced
    };

    Some((result, count))
}

/// Validate all extracted values are identical, return the canonical value.
pub fn require_identical<T>(values: &[T], context: &str) -> Result<T>
where
    T: Clone + Eq + Hash + std::fmt::Display + Ord,
{
    if values.is_empty() {
        return Err(Error::internal_unexpected(format!(
            "No values found in {}",
            context
        )));
    }

    let unique: BTreeSet<&T> = values.iter().collect();
    if unique.len() != 1 {
        let items: Vec<String> = unique.iter().map(|v| v.to_string()).collect();
        return Err(Error::internal_unexpected(format!(
            "Multiple different values found in {}: {}",
            context,
            items.join(", ")
        )));
    }

    Ok(values[0].clone())
}

/// Parse output into non-empty lines.
pub fn lines(output: &str) -> impl Iterator<Item = &str> {
    output.lines().filter(|line| !line.is_empty())
}

/// Parse output into lines with custom filter.
pub fn lines_filtered<'a, F>(output: &'a str, filter: F) -> impl Iterator<Item = &'a str>
where
    F: Fn(&str) -> bool + 'a,
{
    output
        .lines()
        .filter(move |line| !line.is_empty() && filter(line))
}

/// Parse line by splitting on whitespace, returning parts if expected count met.
pub fn split_whitespace(line: &str, min_parts: usize) -> Option<Vec<&str>> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() >= min_parts {
        Some(parts)
    } else {
        None
    }
}

/// Deduplicate preserving first occurrence order.
pub fn dedupe<T>(items: Vec<T>) -> Vec<T>
where
    T: Clone + Eq + Hash,
{
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

/// Parse a potentially combined project:subtarget identifier.
pub fn split_identifier(identifier: &str) -> (&str, Option<&str>) {
    match identifier.split_once(':') {
        Some((project, subtarget)) => {
            let project = project.trim();
            let subtarget = subtarget.trim();
            if subtarget.is_empty() {
                (project, None)
            } else {
                (project, Some(subtarget))
            }
        }
        None => (identifier.trim(), None),
    }
}

/// Extract a string value from a nested JSON path.
pub fn json_path_str<'a>(json: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    let mut current = json;
    for part in path {
        current = current.get(part)?;
    }
    current.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_handles_character_boundaries() {
        for (input, max, suffix, expected) in [
            ("", 0, "...", ""),
            ("abc", 0, "…", "…"),
            ("abc", 3, "...", "abc"),
            ("éclair", 1, "...", "é..."),
            ("a🦀中文z", 2, "…", "a🦀…"),
            ("中文", 1, "", "中"),
            ("é", 1, "...", "é"),
        ] {
            assert_eq!(truncate_chars(input, max, suffix), expected);
        }
        for max in [0, 1, 39, 40, 41, 80] {
            let input = "é🦀中文".repeat(50);
            let middle = truncate_middle(&input, max);
            assert!(middle.chars().count() <= max);
            if max >= 43 {
                assert!(middle.starts_with('é'));
                assert!(middle.ends_with('文'));
            }
        }
        assert_eq!(truncate_tail_chars("aé🦀", 2, "…"), "…é🦀");
        assert_eq!(truncate_tail_chars("é", 0, "…"), "…");
        assert_eq!(truncate_middle("short", 80), "short");
    }

    #[test]
    fn identifiers_normalize_and_compare_case_insensitively() {
        assert_eq!(normalize_identifier("  HeLLo  "), "hello");
        assert!(identifier_eq("  My-Site ", "my-site"));
        assert_eq!(normalize_doc_segment("  My Topic\tName "), "my-topic-name");
        let mut values = vec!["b", "A", "c"];
        values.sort_by(|a, b| cmp_case_insensitive(a, b));
        assert_eq!(values, vec!["A", "b", "c"]);
    }

    #[test]
    fn levenshtein_counts_edit_distance() {
        for (a, b, distance) in [
            ("hello", "hello", 0),
            ("hello", "", 5),
            ("", "world", 5),
            ("cat", "bat", 1),
            ("kitten", "sitting", 3),
        ] {
            assert_eq!(levenshtein(a, b), distance, "{a:?} vs {b:?}");
        }
    }

    #[test]
    fn regex_helpers_extract_and_replace_capture_groups() {
        let pattern = r"v(\d+\.\d+\.\d+)";
        assert_eq!(
            extract_first("Version: v1.2.3", pattern),
            Some("1.2.3".to_string())
        );
        assert_eq!(
            extract_all("v1.0.0 and v2.0.0", pattern).unwrap(),
            vec!["1.0.0", "2.0.0"]
        );
        let (replaced, count) = replace_all("v1.0.0 and v1.0.0", pattern, "2.0.0").unwrap();
        assert_eq!(replaced, "v2.0.0 and v2.0.0");
        assert_eq!(count, 2);
    }

    #[test]
    fn require_identical_accepts_only_one_distinct_value() {
        let same = vec!["1.0.0".to_string(), "1.0.0".to_string()];
        assert_eq!(require_identical(&same, "test").unwrap(), "1.0.0");
        let mixed = vec!["1.0.0".to_string(), "2.0.0".to_string()];
        assert!(require_identical(&mixed, "test").is_err());
        assert!(require_identical::<String>(&[], "test").is_err());
    }

    #[test]
    fn lines_and_dedupe_drop_empties_and_duplicates_in_order() {
        assert_eq!(
            lines("line1\n\nline2\n").collect::<Vec<_>>(),
            vec!["line1", "line2"]
        );
        assert_eq!(dedupe(vec!["a", "b", "a", "c", "b"]), vec!["a", "b", "c"]);
    }

    #[test]
    fn json_path_str_extracts_nested_value() {
        let json = serde_json::json!({"release": {"local_path": "/path/to/file"}});
        assert_eq!(
            json_path_str(&json, &["release", "local_path"]),
            Some("/path/to/file")
        );
    }

    #[test]
    fn split_identifier_preserves_subtarget_colons() {
        assert_eq!(
            split_identifier("project:sub:target"),
            ("project", Some("sub:target"))
        );
    }
}
