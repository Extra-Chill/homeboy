use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use super::super::super::path_usage::{walk_paths_with, PathUsageOptions};
use crate::Result;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

type Inode = (u64, u64);

#[derive(Default)]
struct Accounting {
    candidates: Vec<Candidate>,
    links_remaining: HashMap<Inode, usize>,
    active: Option<Candidate>,
}

struct Candidate {
    path: PathBuf,
    modified: SystemTime,
    unique_bytes: u64,
    links: Vec<(Inode, u64)>,
}

impl Accounting {
    fn visit(
        &mut self,
        target: &Path,
        path: &Path,
        metadata: &fs::Metadata,
        bytes: u64,
        since: SystemTime,
    ) {
        // The walk is depth-first: all entries in a candidate are contiguous.
        if self
            .active
            .as_ref()
            .is_some_and(|active| !path.starts_with(&active.path))
        {
            self.candidates.extend(self.active.take());
        }
        if self.active.is_none() && metadata.is_dir() && is_crate_dir(target, path) {
            // rustc creates a new session and lock entry even when reusing an
            // old session's files by hard link. This updates the crate dir's
            // mtime; the linked files' mtimes need not change. Cargo Fresh
            // does not run rustc and cannot be distinguished here.
            if let Ok(modified) = metadata.modified() {
                if modified < since {
                    self.active = Some(Candidate {
                        path: path.to_owned(),
                        modified,
                        unique_bytes: 0,
                        links: Vec::new(),
                    });
                }
            }
        }
        #[cfg(unix)]
        if !metadata.is_dir() && metadata.nlink() > 1 {
            let inode = (metadata.dev(), metadata.ino());
            *self.links_remaining.entry(inode).or_default() += 1;
            if let Some(active) = &mut self.active {
                active.links.push((inode, bytes));
            }
            return;
        }
        if let Some(active) = &mut self.active {
            active.unique_bytes += bytes;
        }
    }

    fn trim(mut self, bytes: u64, share: u64) -> Result<u64> {
        let mut remaining = bytes;
        self.candidates.extend(self.active);
        self.candidates.sort_unstable_by(|a, b| {
            a.modified
                .cmp(&b.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        for candidate in self.candidates {
            if remaining <= share {
                break;
            }
            fs::remove_dir_all(&candidate.path).map_err(|error| {
                crate::Error::internal_io(
                    error.to_string(),
                    Some(format!("trim {}", candidate.path.display())),
                )
            })?;
            remaining = remaining.saturating_sub(candidate.unique_bytes);
            for (inode, bytes) in candidate.links {
                let links = self.links_remaining.get_mut(&inode).expect("counted inode");
                *links -= 1;
                if *links == 0 {
                    remaining = remaining.saturating_sub(bytes);
                }
            }
        }
        Ok(remaining)
    }
}

/// Measure and trim in one walk. Keep the original total for growth evidence,
/// even if the best-effort trim fails partway through.
pub(in crate::cleanup::cargo_targets) fn measure_and_trim(
    target: &Path,
    since: Option<SystemTime>,
    share: u64,
) -> Result<(u64, Result<u64>)> {
    let mut accounting = Accounting::default();
    let bytes = walk_paths_with(
        vec![target.to_owned()],
        PathUsageOptions {
            dedupe_hard_links: true,
            ..Default::default()
        },
        &mut Instant::now,
        |path, metadata, bytes| {
            if let Some(since) = since {
                accounting.visit(target, path, metadata, bytes, since);
            }
        },
    )?
    .usage
    .allocated_bytes;
    let remaining = if bytes > share && since.is_some() {
        accounting.trim(bytes, share)
    } else {
        Ok(bytes)
    };
    Ok((bytes, remaining))
}

fn is_crate_dir(target: &Path, path: &Path) -> bool {
    let Some((incremental, name)) = path.parent().zip(path.file_name()) else {
        return false;
    };
    if incremental
        .file_name()
        .is_none_or(|name| name != "incremental")
        || !name
            .to_str()
            .and_then(|name| name.rsplit_once('-'))
            .is_some_and(|(krate, hash)| {
                !krate.is_empty()
                    && !hash.is_empty()
                    && hash
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            })
    {
        return false;
    }
    let Some(profile) = incremental
        .parent()
        .and_then(|path| path.strip_prefix(target).ok())
    else {
        return false;
    };
    let mut parts = profile.iter();
    // <profile> or <triple>/<profile>. Never descend into protected Cargo
    // output trees for eviction, even if they contain a matching suffix.
    let allowed = |part: &std::ffi::OsStr| {
        !matches!(
            part.to_str(),
            Some("deps" | ".fingerprint" | "build" | "incremental" | "examples")
        )
    };
    parts.next().is_some_and(allowed) && parts.next().is_none_or(allowed) && parts.next().is_none()
}
