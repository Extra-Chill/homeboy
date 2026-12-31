//! Extension source provenance and remote update probes.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::extension::catalog::{is_extension_linked, load_extension};
use crate::git;
use crate::paths;

/// Check if a string looks like a git URL (vs a local path).
pub fn is_git_url(source: &str) -> bool {
    source.starts_with("http://")
        || source.starts_with("https://")
        || source.starts_with("git@")
        || source.starts_with("ssh://")
        || source.starts_with("file://")
        || source.ends_with(".git")
}

/// Managed refresh snapshots are not development checkouts, even when the
/// install links to them. Find legacy installs by their marker or link target.
pub fn managed_snapshot_path(extension_dir: &Path) -> Option<PathBuf> {
    std::fs::read_link(extension_dir)
        .ok()
        .and_then(|path| managed_snapshot_source(&extension_dir.parent()?.join(path)))
        .or_else(|| managed_snapshot_source(Path::new(&read_source_url(extension_dir)?)))
}

pub(super) fn managed_snapshot_source(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let root = paths::homeboy().ok()?.join("extension-sources");
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    (path.starts_with(&root) || canonical.starts_with(&canonical_root)).then_some(canonical)
}

/// Whether a refresh source names an extant controller-local resource.
///
/// Keep this alongside the source transport classifier so admission and the
/// lifecycle agree about which inputs are local rather than inferring product
/// conventions from extension IDs or manifests.
pub fn is_local_source(source: &str) -> bool {
    !is_git_url(source) && crate::expand_tilde_path(source).exists()
}

/// Check if a git-cloned extension has updates available.
/// Runs `git fetch` then checks if HEAD is behind the remote tracking branch.
/// Returns None for linked extensions or if check fails.
pub fn check_update_available(extension_id: &str) -> Option<UpdateAvailable> {
    check_update_available_with_timeout(extension_id, EXTENSION_UPDATE_PROBE_TIMEOUT)
}

/// The startup update check is advisory, but it runs before every normal CLI
/// command. Keep each extension probe bounded so an unreachable Git transport
/// or credential helper cannot withhold unrelated command output.
const EXTENSION_UPDATE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

fn check_update_available_with_timeout(
    extension_id: &str,
    timeout: Duration,
) -> Option<UpdateAvailable> {
    check_update_available_until(extension_id, Instant::now() + timeout)
}

/// Probe one extension only until the caller-owned startup deadline. The fetch
/// and rev-list phases share that deadline rather than each receiving a full
/// timeout.
pub fn check_update_available_until(
    extension_id: &str,
    deadline: Instant,
) -> Option<UpdateAvailable> {
    let extension_dir = paths::extension(extension_id).ok()?;
    if !extension_dir.exists() || is_extension_linked(extension_id) {
        return None;
    }

    // Check it's a git repo
    if !extension_dir.join(".git").exists() {
        return None;
    }

    let count_str = run_update_phases_with_deadline(deadline, |args, timeout| {
        git::run_git_with_env_timeout(
            &extension_dir,
            args,
            "extension startup update check",
            &[],
            timeout,
        )
        .ok()
    })?;
    let count_str = count_str.trim();
    let behind_count: usize = count_str.parse().ok()?;

    if behind_count == 0 {
        return None;
    }

    // Get installed version
    let extension = load_extension(extension_id).ok()?;
    let installed_version = extension.version.clone();

    Some(UpdateAvailable {
        extension_id: extension_id.to_string(),
        installed_version,
        behind_count,
    })
}

fn run_update_phases_with_deadline<F>(deadline: Instant, mut run: F) -> Option<String>
where
    F: FnMut(&[&str], Duration) -> Option<String>,
{
    run(
        &["fetch", "--quiet"],
        deadline.checked_duration_since(Instant::now())?,
    )?;
    run(
        &["rev-list", "HEAD..@{u}", "--count"],
        deadline.checked_duration_since(Instant::now())?,
    )
}
#[derive(Debug, Clone)]
pub struct UpdateAvailable {
    pub extension_id: String,
    pub installed_version: String,
    pub behind_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use std::time::Instant;

    #[test]
    fn startup_update_probe_bounds_a_hung_extension_fetch() {
        test_support::with_isolated_home(|home| {
            let extension = paths::extension("slow").expect("extension path");
            std::fs::create_dir_all(&extension).expect("extension directory");
            git(&extension, &["init", "-q"]);
            git(&extension, &["config", "protocol.ext.allow", "always"]);
            git(&extension, &["remote", "add", "origin", "ext::sleep 10"]);

            let started = Instant::now();
            let result = check_update_available_with_timeout("slow", Duration::from_millis(50));

            assert!(result.is_none());
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "startup extension update probe exceeded its deadline in {}",
                home.path().display()
            );
        });
    }

    #[test]
    fn update_phases_share_one_deadline() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut timeouts = Vec::new();

        let result = run_update_phases_with_deadline(deadline, |args, timeout| {
            timeouts.push((args[0].to_string(), timeout));
            std::thread::sleep(Duration::from_millis(20));
            Some(if args[0] == "rev-list" {
                "0".to_string()
            } else {
                String::new()
            })
        });

        assert!(result.is_some());
        assert_eq!(timeouts.len(), 2);
        assert!(timeouts[1].1 < timeouts[0].1);
    }

    use crate::test_support::run_git_command as git;
}

pub fn read_source_revision(extension_id: &str) -> Option<String> {
    let extension_dir = paths::extension(extension_id).ok()?;
    read_source_revision_at(&extension_dir)
}

/// Read provenance for an extension at an explicit path. This supports callers
/// that materialize a selected extension outside the ambient extension store.
pub fn read_source_revision_at(extension_dir: &Path) -> Option<String> {
    if !extension_dir.exists() {
        return None;
    }

    // A managed snapshot is identified by its recorded revision, not an
    // incidental enclosing repository or a legacy copy of .git.
    if managed_snapshot_path(extension_dir).is_some() {
        return read_source_metadata_value(extension_dir, "revision");
    }
    git::head_sha(extension_dir).or_else(|| read_source_metadata_value(extension_dir, "revision"))
}

/// Resolve a recorded local source, excluding private snapshot paths.
pub fn recorded_local_source(extension_dir: &Path) -> Option<PathBuf> {
    let source = read_source_url(extension_dir)?;
    if is_git_url(&source) {
        return None;
    }
    let source = crate::expand_tilde_path(source);
    (managed_snapshot_source(&source).is_none()).then_some(source)
}

/// Whether `path` is provenance Homeboy itself writes into an installed
/// extension directory rather than extension source.
///
/// `path` is relative to the repository root that contains the extension (or
/// to the extension directory itself when `extension_rel` is `None`). Only the
/// generated files at the extension root match: a same-named file nested
/// deeper is extension source and must still count.
pub fn is_generated_extension_metadata_path(path: &str, extension_rel: Option<&str>) -> bool {
    [".source-url", ".source-revision", ".source-requested-ref"]
        .iter()
        .any(|name| {
            path == *name
                || extension_rel
                    .filter(|rel| !rel.is_empty())
                    .is_some_and(|rel| path == format!("{rel}/{name}"))
        })
}

/// Whether a committed revision still describes the bytes on disk.
///
/// A git SHA is only a faithful stand-in for extension content while the
/// checkout is clean. Once it is dirty the SHA describes what was *committed*,
/// not what is *there*, which is why revision-only parity silently accepts an
/// edited-but-uncommitted extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionSourceCleanliness {
    /// Git checkout with no uncommitted, in-scope changes: the revision is a
    /// sound content identity.
    Clean,
    /// Git checkout with uncommitted changes: the revision is NOT a content
    /// identity. `changed_paths` is repo-root-relative and capped for display;
    /// `fingerprint` hashes the full in-scope status so overlay provenance can
    /// tell two dirty states apart.
    Dirty {
        changed_paths: Vec<String>,
        fingerprint: String,
    },
    /// Not a git checkout, or git could not answer. Cleanliness is unknown, so
    /// the revision is provenance only and local edits cannot be detected.
    Unknown,
}

/// Maximum number of dirty paths carried into a parity diagnostic. Enough to
/// identify what changed without pasting an entire working tree into an error.
const MAX_REPORTED_DIRTY_PATHS: usize = 10;

pub fn read_source_cleanliness(extension_id: &str) -> ExtensionSourceCleanliness {
    let Ok(extension_dir) = paths::extension(extension_id) else {
        return ExtensionSourceCleanliness::Unknown;
    };
    read_source_cleanliness_at(&extension_dir)
}

/// Classify the extension checkout at an explicit path. This is the single
/// dirtiness predicate: Lab parity gates on it and overlay provenance records
/// it.
///
/// Scoped to the extension directory itself: a monorepo of extensions must not
/// report `rust` as dirty because `nodejs` was edited.
pub fn read_source_cleanliness_at(extension_dir: &Path) -> ExtensionSourceCleanliness {
    if !extension_dir.exists() {
        return ExtensionSourceCleanliness::Unknown;
    }

    // The directory must actually be versioned by the repository that contains
    // it. A stray enclosing repository — a home directory under version
    // control, a temp root inside a checkout — would otherwise report every
    // untracked extension file as an uncommitted edit. Nothing tracked here
    // means the enclosing repository does not describe this extension, so its
    // revision says nothing about these bytes either.
    if git::output_optional(extension_dir, &["ls-files", "--", "."]).is_none() {
        return ExtensionSourceCleanliness::Unknown;
    }

    let Some(status) = git::status_porcelain_scoped(extension_dir) else {
        return ExtensionSourceCleanliness::Unknown;
    };
    let Some(prefix) = git::output_allow_empty(extension_dir, &["rev-parse", "--show-prefix"])
    else {
        return ExtensionSourceCleanliness::Unknown;
    };
    let extension_rel = prefix.trim().trim_end_matches('/');

    let dirty_lines = status
        .lines()
        .filter(|line| {
            dirty_path_from_status_line(line).is_some_and(|path| {
                !is_generated_extension_metadata_path(&path, Some(extension_rel))
            })
        })
        .collect::<Vec<_>>();

    if dirty_lines.is_empty() {
        return ExtensionSourceCleanliness::Clean;
    }
    ExtensionSourceCleanliness::Dirty {
        changed_paths: dirty_lines
            .iter()
            .filter_map(|line| dirty_path_from_status_line(line))
            .take(MAX_REPORTED_DIRTY_PATHS)
            .collect(),
        fingerprint: homeboy_engine_primitives::content_hash::sha256_hex(
            dirty_lines.join("\n").as_bytes(),
        ),
    }
}

pub(super) fn dirty_path_from_status_line(line: &str) -> Option<String> {
    let path = line.get(3..)?.trim();
    if path.is_empty() {
        return None;
    }
    // Renames report `old -> new`; the new path is the one that exists now.
    let path = path
        .rsplit_once(" -> ")
        .map(|(_, new_path)| new_path)
        .unwrap_or(path);
    Some(path.trim_matches('"').replace('\\', "/"))
}

pub(super) fn read_source_metadata_value(extension_dir: &Path, kind: &str) -> Option<String> {
    let sidecar =
        source_metadata_dir(extension_dir).join(source_metadata_file(extension_dir, kind));
    let embedded = extension_dir.join(format!(".source-{kind}"));
    let paths = if extension_dir.is_symlink() {
        [sidecar, embedded]
    } else {
        [embedded, sidecar]
    };

    for path in paths {
        if let Some(value) = std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return Some(value);
        }
    }

    None
}

pub fn read_recorded_source_revision(extension_dir: &Path) -> Option<String> {
    read_source_metadata_value(extension_dir, "revision")
}

pub fn read_source_url(extension_dir: &Path) -> Option<String> {
    read_source_metadata_value(extension_dir, "url")
}

/// A copied install owns provenance inside its directory. Discard metadata
/// from an older link so it cannot supply an unrelated ref or source later.
pub(super) fn clear_linked_source_metadata(extension_dir: &Path) {
    if let (Some(parent), Some(id)) = (extension_dir.parent(), extension_dir.file_name()) {
        for kind in ["url", "revision", "requested-ref"] {
            let _ = std::fs::remove_file(
                parent.join(format!(".{}.source-{kind}", id.to_string_lossy())),
            );
        }
    }
}

pub(super) fn source_metadata_dir(extension_dir: &Path) -> PathBuf {
    if extension_dir.is_symlink() {
        return extension_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
    }

    extension_dir.to_path_buf()
}

fn source_metadata_file(extension_dir: &std::path::Path, kind: &str) -> String {
    if extension_dir.is_symlink() {
        if let Some(name) = extension_dir.file_name().and_then(|name| name.to_str()) {
            return format!(".{name}.source-{kind}");
        }
    }

    format!(".source-{kind}")
}

#[cfg(test)]
mod cleanliness_tests {
    use super::*;

    #[test]
    fn status_lines_yield_the_current_path() {
        for (line, expected) in [
            (" M rust/lint.sh", "rust/lint.sh"),
            ("?? rust/new-step.sh", "rust/new-step.sh"),
            ("M  rust/lint.sh", "rust/lint.sh"),
            // Renames report `old -> new`; the new path is the one on disk.
            ("R  rust/old.sh -> rust/new.sh", "rust/new.sh"),
        ] {
            assert_eq!(
                dirty_path_from_status_line(line).as_deref(),
                Some(expected),
                "{line}"
            );
        }
    }

    #[test]
    fn generated_install_metadata_is_only_the_extension_root_files() {
        assert!(is_generated_extension_metadata_path(".source-url", None));
        assert!(is_generated_extension_metadata_path(
            "rust/.source-revision",
            Some("rust")
        ));
        assert!(is_generated_extension_metadata_path(
            "rust/.source-requested-ref",
            Some("rust")
        ));
        assert!(!is_generated_extension_metadata_path(
            "rust/lint.sh",
            Some("rust")
        ));
        assert!(!is_generated_extension_metadata_path(
            "rust/source-url.md",
            Some("rust")
        ));
        // A same-named file nested inside the extension is source, not metadata.
        assert!(!is_generated_extension_metadata_path(
            "rust/.source-url",
            None
        ));
        assert!(!is_generated_extension_metadata_path(
            "rust/fixtures/.source-url",
            Some("rust")
        ));
    }

    fn dirty_paths(cleanliness: ExtensionSourceCleanliness) -> Option<Vec<String>> {
        match cleanliness {
            ExtensionSourceCleanliness::Dirty { changed_paths, .. } => Some(changed_paths),
            _ => None,
        }
    }

    use crate::test_support::run_git_command as git;

    fn commit_all(path: &Path) {
        git(path, &["init", "-b", "main"]);
        git(path, &["config", "user.email", "test@example.com"]);
        git(path, &["config", "user.name", "Homeboy Test"]);
        git(path, &["add", "."]);
        git(path, &["commit", "-m", "initial"]);
    }

    #[test]
    fn missing_or_non_git_extension_directories_are_unknown_not_clean() {
        let missing = Path::new("/nonexistent/homeboy/extension/for/cleanliness");
        assert_eq!(
            read_source_cleanliness_at(missing),
            ExtensionSourceCleanliness::Unknown
        );

        let dir = tempfile::tempdir().expect("extension dir");
        std::fs::write(dir.path().join("rust.json"), r#"{"id":"rust"}"#).expect("manifest");
        assert_eq!(
            read_source_cleanliness_at(dir.path()),
            ExtensionSourceCleanliness::Unknown
        );
    }

    /// A committed checkout is clean, stays clean with Homeboy's generated
    /// install metadata written beside it, and turns dirty on a real edit.
    #[test]
    fn committed_checkout_is_clean_until_extension_source_is_edited() {
        let dir = tempfile::tempdir().expect("extension dir");
        std::fs::write(dir.path().join("rust.json"), r#"{"id":"rust"}"#).expect("manifest");
        std::fs::write(dir.path().join("lint.sh"), "echo committed\n").expect("step");
        commit_all(dir.path());
        std::fs::write(dir.path().join(".source-url"), "https://example.test/rust")
            .expect("source url");
        std::fs::write(dir.path().join(".source-revision"), "abc123").expect("source revision");
        std::fs::write(dir.path().join(".source-requested-ref"), "main").expect("requested ref");

        assert_eq!(
            read_source_cleanliness_at(dir.path()),
            ExtensionSourceCleanliness::Clean
        );

        std::fs::write(dir.path().join("lint.sh"), "echo edited\n").expect("edit");
        assert_eq!(
            dirty_paths(read_source_cleanliness_at(dir.path())),
            Some(vec!["lint.sh".to_string()])
        );
    }

    #[test]
    fn monorepo_install_metadata_is_ignored_but_setup_artifacts_are_dirty() {
        let repo = tempfile::tempdir().expect("monorepo");
        let rust = repo.path().join("rust");
        std::fs::create_dir_all(&rust).expect("rust dir");
        std::fs::write(rust.join("rust.json"), r#"{"id":"rust"}"#).expect("manifest");
        commit_all(repo.path());
        std::fs::write(rust.join(".source-url"), "https://example.test/x").expect("url");
        std::fs::write(rust.join(".source-requested-ref"), "main").expect("ref");

        assert_eq!(
            read_source_cleanliness_at(&rust),
            ExtensionSourceCleanliness::Clean
        );

        // Setup artifacts are not metadata Homeboy generates: they stay dirt.
        std::fs::write(rust.join("setup-output.bin"), "built").expect("artifact");
        let first = read_source_cleanliness_at(&rust);
        assert_eq!(
            dirty_paths(first.clone()),
            Some(vec!["rust/setup-output.bin".to_string()])
        );

        std::fs::write(rust.join("other.bin"), "built").expect("artifact");
        let second = read_source_cleanliness_at(&rust);
        let fingerprint = |c: &ExtensionSourceCleanliness| match c {
            ExtensionSourceCleanliness::Dirty { fingerprint, .. } => fingerprint.clone(),
            _ => panic!("expected dirty"),
        };
        assert_ne!(fingerprint(&first), fingerprint(&second));
    }

    /// A repository that merely encloses the extension directory without
    /// tracking any of it does not describe those bytes, so cleanliness is
    /// unknown rather than dirty. Without this, an untracked extension under a
    /// version-controlled home would fail parity on every dispatch.
    #[test]
    fn an_untracked_directory_inside_an_enclosing_repo_is_unknown_not_dirty() {
        let repo = tempfile::tempdir().expect("enclosing repo");
        std::fs::write(repo.path().join("README.md"), "enclosing\n").expect("readme");
        commit_all(repo.path());
        let extension_dir = repo.path().join("untracked/extensions/rust");
        std::fs::create_dir_all(&extension_dir).expect("extension dir");
        std::fs::write(extension_dir.join("rust.json"), r#"{"id":"rust"}"#).expect("manifest");

        assert_eq!(
            read_source_cleanliness_at(&extension_dir),
            ExtensionSourceCleanliness::Unknown
        );
    }

    #[test]
    fn a_dirty_sibling_extension_does_not_make_this_extension_dirty() {
        let repo = tempfile::tempdir().expect("monorepo");
        let rust = repo.path().join("rust");
        let nodejs = repo.path().join("nodejs");
        std::fs::create_dir_all(&rust).expect("rust dir");
        std::fs::create_dir_all(&nodejs).expect("nodejs dir");
        std::fs::write(rust.join("lint.sh"), "echo rust\n").expect("rust step");
        std::fs::write(nodejs.join("lint.sh"), "echo nodejs\n").expect("nodejs step");
        commit_all(repo.path());
        std::fs::write(nodejs.join("lint.sh"), "echo edited\n").expect("edit sibling");

        assert_eq!(
            read_source_cleanliness_at(&rust),
            ExtensionSourceCleanliness::Clean
        );
        assert_eq!(
            dirty_paths(read_source_cleanliness_at(&nodejs)),
            Some(vec!["nodejs/lint.sh".to_string()])
        );
    }
}
