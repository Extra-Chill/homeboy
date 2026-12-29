//! File layout shared by Git probes and the process-free primary-path classifier.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(crate) struct CheckoutFiles {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub(super) config: gix_config::File,
}

impl CheckoutFiles {
    pub(crate) fn ordinary_worktree(&self) -> bool {
        self.config.raw_value("core.worktree").is_err()
            && matches!(self.config.boolean("core.bare"), Ok(None | Some(false)))
            && self.config.sections_by_name("include").is_none()
            && self.config.sections_by_name("includeif").is_none()
    }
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
    let unsupported = || io::Error::other("Git layout requires Git discovery");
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
        let head = read_small_git_metadata(&git_dir.join("HEAD"))?;
        let head = head.trim_end_matches(['\n', '\r']);
        if !(head.starts_with("ref: refs/")
            || matches!(head.len(), 40 | 64) && head.bytes().all(|byte| byte.is_ascii_hexdigit()))
            || !common_dir.join("objects").is_dir()
            || !common_dir.join("refs").is_dir()
        {
            return Err(unsupported());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let entry = fs::metadata(root.join(".git"))?;
            let worktree = fs::metadata(root)?;
            let checkout = fs::metadata(&start)?;
            let git = fs::metadata(&git_dir)?;
            let common = fs::metadata(&common_dir)?;
            let uid = rustix::process::geteuid().as_raw();
            if worktree.dev() != checkout.dev()
                || [entry, worktree, git, common]
                    .iter()
                    .any(|m| m.uid() != uid)
            {
                return Err(unsupported());
            }
        }
        let common_dir = common_dir.canonicalize()?;
        let config = read_git_config(&common_dir.join("config")).ok_or_else(unsupported)?;
        // Repository extensions and explicit work trees can change discovery.
        // Keep the file path limited to layouts with ordinary Git semantics.
        if config
            .raw_values("core.repositoryformatversion")
            .is_ok_and(|versions| versions.iter().any(|v| v.as_slice() != b"0"))
            || config.sections_by_name("extensions").is_some()
        {
            return Err(unsupported());
        }
        return Ok(Some(CheckoutFiles {
            root: root.to_path_buf(),
            git_dir,
            common_dir,
            config,
        }));
    }
    Ok(None)
}

pub(crate) fn discovery_overridden() -> bool {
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

fn read_git_config(path: &Path) -> Option<gix_config::File> {
    use gix_config::{file::Metadata, Source};
    let text = match read_small_git_metadata(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(_) => return None,
    };
    gix_config::File::from_bytes_no_includes(
        text.as_bytes(),
        Metadata::from(Source::Local).at(path.to_path_buf()),
        Default::default(),
    )
    .ok()
}

fn read_small_git_metadata(path: &Path) -> io::Result<String> {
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
