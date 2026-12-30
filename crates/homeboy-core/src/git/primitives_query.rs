//! Read-only git query primitives: resolving refs, reading HEAD SHAs, porcelain
//! status, remotes, and repository roots.
//!
//! Split out of `primitives.rs` to keep mutating operations (clone, stage,
//! commit, branch updates) separate from pure reads.

use std::path::{Path, PathBuf};

use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

/// Default deadline for read-only git probes issued by catalog/discovery code
/// paths.
///
/// A diagnostic read must answer quickly. `git rev-parse` looks cheap but can
/// block indefinitely on a wedged filesystem, a stuck index lock, a hanging
/// fsmonitor, or a credential helper, which turned provider-catalog discovery
/// into an unbounded hang (#9763). Discovery callers use the bounded probes
/// below so a stuck repository degrades to a labelled partial instead.
pub const DEFAULT_GIT_READ_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Outcome of a bounded read-only git probe.
///
/// `Unresolved` and `TimedOut` are deliberately distinct: the first is a normal
/// negative answer (not a repo, command failed, empty output), the second is a
/// missing answer the caller must label rather than silently report as absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedGitRead {
    /// The probe completed with trimmed, non-empty stdout.
    Resolved(String),
    /// The probe completed without a usable answer.
    Unresolved,
    /// The probe exceeded its deadline; its process group was terminated.
    TimedOut,
}

impl BoundedGitRead {
    /// The resolved value, or `None` for both negative outcomes.
    pub fn resolved(self) -> Option<String> {
        match self {
            Self::Resolved(value) => Some(value),
            Self::Unresolved | Self::TimedOut => None,
        }
    }

    /// Whether the probe ran out of budget rather than answering.
    pub fn timed_out(&self) -> bool {
        matches!(self, Self::TimedOut)
    }
}

/// Run a read-only git command under a deadline, terminating its isolated
/// process group on expiry.
///
/// Mirrors [`output_optional`] but never blocks past `timeout`.
pub fn output_optional_within(git_root: &Path, args: &[&str], timeout: Duration) -> BoundedGitRead {
    let output = match super::run_git_output_with_env_timeout(
        git_root,
        args,
        "Git read probe",
        &[],
        timeout,
    ) {
        Ok(output) if output.status.success() => output,
        Err(error) if error.message.starts_with("Git read probe timed out") => {
            return BoundedGitRead::TimedOut
        }
        _ => return BoundedGitRead::Unresolved,
    };
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        BoundedGitRead::Unresolved
    } else {
        BoundedGitRead::Resolved(value)
    }
}

/// Get the full HEAD commit SHA under a deadline.
pub fn head_sha_within(git_root: &Path, timeout: Duration) -> BoundedGitRead {
    output_optional_within(git_root, &["rev-parse", "HEAD"], timeout)
}

/// Resolve a git revision to its commit/object id, returning None when the ref
/// cannot be resolved.
pub fn rev_parse(git_root: &Path, git_ref: &str) -> Option<String> {
    output_optional(git_root, &["rev-parse", git_ref])
}

/// Run a git command and return stdout bytes when the command succeeds.
pub fn output_optional_bytes(git_root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = super::run_git_output(git_root, args, "Git query").ok()?;

    output.status.success().then_some(output.stdout)
}

/// Run a git command and return trimmed stdout when the command succeeds and is non-empty.
pub fn output_optional(git_root: &Path, args: &[&str]) -> Option<String> {
    let output = output_optional_bytes(git_root, args)?;
    let value = String::from_utf8_lossy(&output).trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// Run a git command (via `git -C <path>`) and return trimmed stdout on success,
/// *including* the empty string.
///
/// Unlike [`output_optional`], a successful command that produces no output
/// yields `Some("")` rather than `None` — empty output is a valid result for
/// commands like `git status --porcelain` on a clean tree, and some callers
/// need to distinguish "ran clean" (`Some("")`) from "failed" (`None`). Callers
/// that require non-empty output validate it themselves.
pub fn output_allow_empty(path: &Path, args: &[&str]) -> Option<String> {
    output_optional_bytes(path, args)
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
}

/// Get the full HEAD commit SHA from a git directory.
pub fn head_sha(git_root: &Path) -> Option<String> {
    output_optional(git_root, &["rev-parse", "HEAD"])
}

/// Get the short HEAD commit SHA from a git directory.
pub fn head_sha_short(git_root: &Path) -> Option<String> {
    output_optional(git_root, &["rev-parse", "--short", "HEAD"])
}

/// Get porcelain status bytes from a git directory.
pub fn status_porcelain_bytes(git_root: &Path) -> Option<Vec<u8>> {
    output_optional_bytes(git_root, &["status", "--porcelain=v1", "-z"])
}

/// Get porcelain status text limited to `dir` itself rather than the whole
/// repository.
///
/// `git status` reports the entire repository no matter which subdirectory it
/// runs from. Callers that ask "did *this* directory change" — a single
/// extension inside a monorepo checkout of many extensions, for example — need
/// the `-- .` pathspec so an unrelated sibling's edits do not answer for it.
/// Paths in the output stay repo-root-relative, as porcelain always reports
/// them.
///
/// Returns `None` when `dir` is not inside a git repository or git could not
/// answer; `Some("")` is a clean, in-scope tree.
pub fn status_porcelain_scoped(dir: &Path) -> Option<String> {
    output_optional_bytes(dir, &["status", "--porcelain=v1", "--", "."])
        .map(|output| String::from_utf8_lossy(&output).to_string())
}

/// Get porcelain status text from a git directory.
pub fn status_porcelain(git_root: &Path) -> Option<String> {
    output_optional_bytes(
        git_root,
        &["--no-optional-locks", "status", "--porcelain=v1"],
    )
    .map(|output| String::from_utf8_lossy(&output).to_string())
}

/// Get a remote URL from a git directory.
pub fn remote_url(git_root: &Path, remote: &str) -> Option<String> {
    output_optional(git_root, &["remote", "get-url", remote])
}

/// Get the git repository root directory from any path within the repo.
pub fn toplevel(git_root: &Path) -> Option<String> {
    repo_root(git_root).map(|root| root.to_string_lossy().into_owned())
}

/// Get the git repository root directory from any path within the repo.
/// Discover ordinary checkouts from files; let Git resolve unusual layouts.
pub fn repo_root(path: &Path) -> Option<PathBuf> {
    // Windows canonicalization yields verbatim paths, not Git's Win32 path spelling.
    #[cfg(not(windows))]
    match super::ordinary_checkout_files(path, true) {
        Ok(Some(checkout)) => return Some(checkout.root),
        Ok(None) => return None,
        Err(_) => {}
    }
    output_optional(path, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

pub fn current_branch(git_root: &Path) -> Option<String> {
    output_optional(git_root, &["branch", "--show-current"])
}

pub fn remote_origin_url(git_root: &Path) -> Option<String> {
    remote_url(git_root, "origin")
}

pub(crate) fn remote_repository_name(remote: &str) -> String {
    let remote = remote.trim_end_matches(['/', '\\']).to_ascii_lowercase();
    let name = remote.rsplit(['/', '\\', ':']).next().unwrap_or_default();
    name.strip_suffix(".git").unwrap_or(name).to_owned()
}

/// Rule out unrelated origins without interpreting Git config. Git still
/// decides whether a potential match has the same effective origin URL.
pub(crate) fn origin_may_match(common_dir: Option<&Path>, repo_name: &str) -> bool {
    let Some(config) =
        common_dir.and_then(|dir| super::read_small_git_metadata(&dir.join("config")).ok())
    else {
        return true;
    };
    let config = config.to_ascii_lowercase();
    // A prefix rewrite normally leaves the repository name in the local text.
    // The exception is a global insteadOf prefix covering the entire URL.
    config.contains(repo_name)
        || config.lines().any(|line| {
            super::checkout_files::section_header(line)
                .is_some_and(|section| section.starts_with("include"))
                || line.contains("insteadof")
        })
}

/// Get the short HEAD revision from a git directory.
pub fn short_head_revision(dir: &Path) -> Option<String> {
    head_sha_short(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::run_git_command as git;

    #[test]
    fn optional_helpers_return_head_remote_toplevel_and_clean_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "--quiet"]);
        git(
            dir.path(),
            &["remote", "add", "origin", "https://example.test/repo.git"],
        );
        std::fs::write(dir.path().join("README.md"), "hello\n").expect("write fixture file");
        git(dir.path(), &["add", "README.md"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Homeboy Test",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "initial",
            ],
        );

        assert_eq!(
            Path::new(&toplevel(dir.path()).expect("git toplevel"))
                .canonicalize()
                .expect("canonical git toplevel"),
            dir.path().canonicalize().expect("canonical fixture dir")
        );
        assert_eq!(
            remote_url(dir.path(), "origin").as_deref(),
            Some("https://example.test/repo.git")
        );
        assert!(head_sha(dir.path()).is_some());
        assert!(head_sha_short(dir.path()).is_some());
        assert_eq!(status_porcelain(dir.path()).as_deref(), Some(""));
        assert_eq!(
            status_porcelain_bytes(dir.path()).as_deref(),
            Some(&b""[..])
        );

        assert_eq!(
            head_sha_within(dir.path(), DEFAULT_GIT_READ_PROBE_TIMEOUT).resolved(),
            head_sha(dir.path()),
            "the bounded probe must agree with the unbounded one when git answers in time"
        );
    }

    #[cfg(unix)]
    #[test]
    fn repo_root_matches_git_without_spawning_it_for_ordinary_checkouts() {
        use crate::test_support::{with_isolated_home, with_isolated_signal_test, EnvVarGuard};
        use std::{fs, os::unix::fs::symlink};

        with_isolated_signal_test(
            module_path!(),
            "repo_root_matches_git_without_spawning_it_for_ordinary_checkouts",
            || {
                with_isolated_home(|home| {
                    let root = home.path().join("checkout");
                    let nested = root.join("src/nested");
                    let link = home.path().join("symlink");
                    let worktree = home.path().join("worktree");
                    let bare = home.path().join("bare.git");
                    let outside = home.path().join("outside");
                    fs::create_dir_all(&nested).unwrap();
                    fs::create_dir(&bare).unwrap();
                    fs::create_dir(&outside).unwrap();
                    symlink(&root, &link).unwrap();
                    git(&root, &["init", "-q"]);
                    git(&bare, &["init", "-q", "--bare"]);
                    git(
                        &root,
                        &[
                            "-c",
                            "user.name=Fixture",
                            "-c",
                            "user.email=fixture@example.test",
                            "commit",
                            "-qm",
                            "initial",
                            "--allow-empty",
                        ],
                    );
                    git(
                        &root,
                        &[
                            "worktree",
                            "add",
                            "-q",
                            "--detach",
                            worktree.to_str().unwrap(),
                        ],
                    );
                    git(
                        &worktree,
                        &[
                            "-c",
                            "protocol.file.allow=always",
                            "submodule",
                            "add",
                            "-q",
                            root.to_str().unwrap(),
                            "module",
                        ],
                    );

                    let submodule = worktree.join("module");
                    let trace = home.path().join("git-trace.jsonl");
                    for (path, expected, process_free) in [
                        (root.clone(), Some(root.as_path()), true),
                        (nested, Some(root.as_path()), true),
                        (link.clone(), Some(root.as_path()), true),
                        (link.join("src/nested"), Some(root.as_path()), true),
                        (worktree.clone(), Some(worktree.as_path()), true),
                        (submodule.clone(), Some(submodule.as_path()), false),
                        (bare, None, false),
                        (outside, None, true),
                    ] {
                        let git_root = output_optional(&path, &["rev-parse", "--show-toplevel"])
                            .map(PathBuf::from);
                        assert_eq!(
                            git_root,
                            expected.map(|p| p.canonicalize().unwrap()),
                            "{path:?}"
                        );
                        fs::write(&trace, "").unwrap();
                        let _trace = EnvVarGuard::set("GIT_TRACE2_EVENT", &trace);
                        assert_eq!(repo_root(&path), git_root, "{path:?}");
                        assert_eq!(
                            fs::metadata(&trace).unwrap().len() == 0,
                            process_free,
                            "{path:?}"
                        );
                    }
                })
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_probe_separates_unresolved_from_timed_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            head_sha_within(dir.path(), DEFAULT_GIT_READ_PROBE_TIMEOUT),
            BoundedGitRead::Unresolved,
            "outside a repository the probe answers unresolved, not timed out"
        );
        git(dir.path(), &["init", "--quiet"]);

        // A shell alias that outlives the budget is the deterministic stand-in
        // for a wedged repository. The probe must terminate the child process
        // group and return a labelled `TimedOut` rather than block, and that
        // outcome must never be mistaken for "no revision" (#9763).
        let started = Instant::now();
        let probe = output_optional_within(
            dir.path(),
            &["-c", "alias.hbprobehang=!sleep 30", "hbprobehang"],
            Duration::from_millis(200),
        );

        assert!(
            probe.timed_out(),
            "expected a timed-out probe, got {probe:?}"
        );
        assert_ne!(probe, BoundedGitRead::Unresolved);
        assert_eq!(probe.resolved(), None);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "bounded probe must not wait for the wedged child"
        );
    }
}
