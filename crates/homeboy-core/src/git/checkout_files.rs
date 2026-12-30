//! File layout shared by Git probes and the process-free primary-path classifier.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(crate) struct CheckoutFiles {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

/// `Ok(None)` means no repository was found; an error leaves discovery to Git.
pub(crate) fn checkout_files(path: &Path) -> io::Result<Option<CheckoutFiles>> {
    let start = match path.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !start.is_dir() {
        return Ok(None);
    }
    let unsupported = unsupported_layout;
    for root in start.ancestors() {
        let marker = root.join(".git");
        let git_dir = match fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_dir() => marker,
            Ok(metadata) if metadata.is_file() || metadata.is_symlink() => {
                if marker.is_dir() {
                    marker
                } else {
                    let value = read_small_git_metadata(&marker)?;
                    let value = value.trim_end_matches(['\n', '\r']);
                    let target = value.strip_prefix("gitdir: ").filter(|s| !s.is_empty());
                    root.join(target.ok_or_else(unsupported)?)
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A bare repository (or invocation inside .git) has no marker.
                if root.join("HEAD").exists()
                    && (root.join("objects").exists() || root.join("commondir").exists())
                {
                    return Err(unsupported());
                }
                continue;
            }
            Err(error) => return Err(error),
            _ => return Err(unsupported()),
        };
        let common_dir = match read_small_git_metadata(&git_dir.join("commondir")) {
            Ok(value) => {
                let target = value.trim_end_matches(['\n', '\r']);
                if target.is_empty() {
                    return Err(unsupported());
                }
                git_dir.join(target)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => git_dir.clone(),
            Err(error) => return Err(error),
        };
        return Ok(Some(CheckoutFiles {
            root: root.to_path_buf(),
            git_dir,
            common_dir,
        }));
    }
    Ok(None)
}

/// Use file discovery only where the layout and config indicate an ordinary
/// worktree. Leave other layouts and explicit discovery overrides to Git.
pub(crate) fn ordinary_checkout_files(
    path: &Path,
    require_worktree_root: bool,
) -> io::Result<Option<CheckoutFiles>> {
    if discovery_overridden() {
        return Err(unsupported_layout());
    }
    let Some(mut checkout) = checkout_files(path)? else {
        return Ok(None);
    };
    let head = read_small_git_metadata(&checkout.git_dir.join("HEAD"))?;
    let head = head.trim_end_matches(['\n', '\r']);
    if !(head.starts_with("ref: refs/")
        || matches!(head.len(), 40 | 64) && head.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || !checkout.common_dir.join("objects").is_dir()
        || !checkout.common_dir.join("refs").is_dir()
    {
        return Err(unsupported_layout());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let worktree = fs::metadata(&checkout.root)?;
        let entry = fs::metadata(checkout.root.join(".git"))?;
        let git = fs::metadata(&checkout.git_dir)?;
        let common = fs::metadata(&checkout.common_dir)?;
        let uid = rustix::process::geteuid().as_raw();
        if worktree.dev() != fs::metadata(path)?.dev()
            || [entry, worktree, git, common]
                .iter()
                .any(|m| m.uid() != uid)
        {
            return Err(unsupported_layout());
        }
    }
    checkout.common_dir = checkout.common_dir.canonicalize()?;
    let config = read_small_git_metadata(&checkout.common_dir.join("config"))?;
    if config.to_ascii_lowercase().lines().any(|line| {
        let line = line.trim();
        if let Some(section) = section_header(line) {
            return section.starts_with("extensions")
                || require_worktree_root && section.starts_with("include");
        }
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        match key.trim() {
            // core.worktree (normally present for submodules) and core.bare
            // can change --show-toplevel, but don't change the common dir.
            "worktree" => require_worktree_root,
            "bare" => require_worktree_root && value.trim() != "false",
            "repositoryformatversion" => value.trim() != "0",
            _ => false,
        }
    }) {
        return Err(unsupported_layout());
    }
    Ok(Some(checkout))
}

pub(super) fn section_header(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix('[').map(str::trim_start)
}

fn unsupported_layout() -> io::Error {
    io::Error::other("Git layout requires Git discovery")
}

fn discovery_overridden() -> bool {
    [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some())
}

pub(crate) fn read_small_git_metadata(path: &Path) -> io::Result<String> {
    const MAX_BYTES: u64 = 1024 * 1024;
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::other("Git metadata is not a regular file"));
    }
    let mut value = String::new();
    fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut value)?;
    if value.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("Git metadata exceeds read limit"));
    }
    Ok(value)
}
