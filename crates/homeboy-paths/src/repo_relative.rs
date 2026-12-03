/// Select the lexical rules for a path comparison. None of these policies
/// resolves symlinks or proves filesystem containment.
#[derive(Clone, Copy)]
pub enum RepoPathPolicy {
    /// Reject absolute paths and all parent segments.
    Strict,
    /// Resolve parent segments but reject absolute paths and escapes.
    CollapseWithinRoot,
    /// Compare release artifact selectors with or without a leading slash.
    StripRoot,
    /// Preserve Unix remote paths, including roots and parents. Collapsing a
    /// parent could change its meaning when a remote segment is a symlink.
    RemoteUnix,
}

/// Normalize a repository path or a remote Unix comparison key. Outside the
/// remote policy both slash spellings are separators, and drive prefixes and
/// empty results are rejected.
pub fn normalize_repo_path(path: &str, policy: RepoPathPolicy) -> Option<String> {
    let remote = matches!(policy, RepoPathPolicy::RemoteUnix);
    let separator = |c| c == '/' || (!remote && c == '\\');
    let rooted = path.starts_with(separator);
    if rooted
        && !matches!(
            policy,
            RepoPathPolicy::RemoteUnix | RepoPathPolicy::StripRoot
        )
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split(separator) {
        match part {
            "" | "." => continue,
            ".." if remote => parts.push(part),
            ".." if matches!(policy, RepoPathPolicy::CollapseWithinRoot) => {
                parts.pop()?;
            }
            ".." => return None,
            part if !remote
                && parts.is_empty()
                && part.as_bytes().get(1) == Some(&b':')
                && part.as_bytes()[0].is_ascii_alphabetic() =>
            {
                return None
            }
            part => parts.push(part),
        }
    }
    if remote && rooted {
        Some(format!("/{}", parts.join("/")))
    } else {
        (remote || !parts.is_empty()).then(|| parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_repo_path, RepoPathPolicy::*};

    #[test]
    fn policies_normalize_repo_paths() {
        let policies = [Strict, CollapseWithinRoot, StripRoot, RemoteUnix];
        let cases = [
            (
                "a/./b",
                [Some("a/b"), Some("a/b"), Some("a/b"), Some("a/b")],
            ),
            ("a/../b", [None, Some("b"), None, Some("a/../b")]),
            ("../x", [None, None, None, Some("../x")]),
            ("/abs", [None, None, Some("abs"), Some("/abs")]),
            (
                r"a\b",
                [Some("a/b"), Some("a/b"), Some("a/b"), Some(r"a\b")],
            ),
            (r"C:\abs", [None, None, None, Some(r"C:\abs")]),
        ];
        for (input, expected) in cases {
            for (policy, expected) in policies.into_iter().zip(expected) {
                assert_eq!(
                    normalize_repo_path(input, policy).as_deref(),
                    expected,
                    "{input:?}"
                );
            }
        }
    }
}
