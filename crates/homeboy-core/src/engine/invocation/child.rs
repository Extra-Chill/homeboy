use crate::engine::resource::ChildProcessIdentity;
use crate::error::{Error, Result};
use crate::paths;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{json_excerpt, parse_context};

const CHILD_RECORD_DIR: &str = "invocation-children";
const CHILD_CLEANUP_GRACE: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub struct InvocationChildGuard {
    pub(crate) path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationChildRecord {
    pub invocation_id: String,
    pub owner_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_started_at: Option<String>,
    #[serde(flatten)]
    pub child: ChildProcessIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgid: Option<i32>,
    pub started_at: String,
}

impl Drop for InvocationChildGuard {
    fn drop(&mut self) {
        let _ = remove_record(&self.path);
        if let Some(dir) = self.path.parent() {
            let _ = remove_empty_dir(dir);
        }
    }
}

pub fn register_child_process(
    invocation_id: &str,
    root_pid: u32,
    pgid: Option<i32>,
    command_label: String,
) -> Result<InvocationChildGuard> {
    register_child_process_in_root(
        &paths::homeboy()?,
        invocation_id,
        root_pid,
        pgid,
        command_label,
    )
}

/// [`register_child_process`] against an already-resolved config root.
///
/// The guard retains the *resolved* record path, so release is already
/// root-stable: `Drop` removes that file and attempts to remove its parent
/// without re-resolving the config root.
pub fn register_child_process_in_root(
    config_root: &Path,
    invocation_id: &str,
    root_pid: u32,
    pgid: Option<i32>,
    command_label: String,
) -> Result<InvocationChildGuard> {
    let record = InvocationChildRecord {
        invocation_id: invocation_id.to_string(),
        owner_pid: std::process::id(),
        owner_started_at: InvocationChildRecord::process_started_at(std::process::id()),
        child: ChildProcessIdentity {
            root_pid,
            command_label,
        },
        root_started_at: InvocationChildRecord::process_started_at(root_pid),
        pgid,
        started_at: chrono::Utc::now().to_rfc3339(),
    };
    let path = InvocationChildRecord::record_path_in_root(config_root, invocation_id, root_pid);
    let json = serde_json::to_string_pretty(&record).map_err(|e| {
        Error::internal_unexpected(format!(
            "Failed to serialize invocation child record: {}",
            e
        ))
    })?;
    let root = InvocationChildRecord::root_in_root(config_root);
    fs::create_dir_all(&root).map_err(|e| child_io_error("create directory", &root, e, "dir"))?;
    // Publish complete JSON in one step. Stage outside the invocation folder
    // so an interrupted write cannot leave that folder permanently non-empty.
    let mut pending = tempfile::NamedTempFile::new_in(&root)
        .map_err(|e| child_io_error("stage record", &path, e, "write"))?;
    pending
        .write_all(json.as_bytes())
        .map_err(|e| child_io_error("write record", &path, e, "write"))?;

    let dir = InvocationChildRecord::children_dir_in_root(config_root, invocation_id);
    loop {
        fs::create_dir_all(&dir).map_err(|e| child_io_error("create directory", &dir, e, "dir"))?;
        match pending.persist(&path) {
            Ok(_) => return Ok(InvocationChildGuard { path }),
            // A sweep or the last guard may have removed the empty directory.
            Err(e) if e.error.kind() == io::ErrorKind::NotFound => pending = e.file,
            Err(e) => return Err(child_io_error("publish record", &path, e.error, "write")),
        }
    }
}

fn child_io_error(action: &str, path: &Path, error: io::Error, operation: &str) -> Error {
    Error::internal_io(
        format!(
            "Failed to {action} for invocation children at {}: {error}",
            path.display()
        ),
        Some(format!("invocation.child.{operation}")),
    )
}

fn ignore_missing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn entries_in_dir(dir: &Path) -> Result<impl Iterator<Item = Result<fs::DirEntry>> + '_> {
    let entries = ignore_missing(fs::read_dir(dir))
        .map_err(|e| child_io_error("read directory", dir, e, "read"))?;
    Ok(entries.into_iter().flatten().filter_map(|entry| {
        ignore_missing(entry)
            .map_err(|e| child_io_error("read directory entry", dir, e, "entry"))
            .transpose()
    }))
}

fn remove_record(path: &Path) -> Result<()> {
    ignore_missing(fs::remove_file(path))
        .map_err(|e| child_io_error("remove record", path, e, "remove"))?;
    Ok(())
}

fn remove_empty_dir(dir: &Path) -> Result<()> {
    match ignore_missing(fs::remove_dir(dir)) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        Err(e) => Err(child_io_error("remove directory", dir, e, "remove")),
    }
}

pub fn cleanup_stale_child_records_in_root(config_root: &Path) -> Result<usize> {
    let mut cleaned = 0;
    let root = InvocationChildRecord::root_in_root(config_root);
    for entry in entries_in_dir(&root)? {
        let entry = entry?;
        let dir = entry.path();
        let file_type = ignore_missing(entry.file_type())
            .map_err(|e| child_io_error("read entry type", &dir, e, "entry"))?;
        if !file_type.is_some_and(|kind| kind.is_dir()) {
            continue;
        }
        for child_path in InvocationChildRecord::files_in_dir(&dir)? {
            let Some(content) = ignore_missing(fs::read_to_string(&child_path))
                .map_err(|e| child_io_error("read record", &child_path, e, "read"))?
            else {
                continue;
            };
            if content.trim().is_empty() {
                remove_record(&child_path)?;
                continue;
            }
            let record = InvocationChildRecord::decode(&child_path, &content)?;
            if record.owner_is_gone() {
                if record.cleanup() {
                    cleaned += 1;
                }
                remove_record(&child_path)?;
            }
        }
        remove_empty_dir(&dir)?;
    }
    Ok(cleaned)
}

impl InvocationChildRecord {
    /// Child-record root below an already-resolved config root.
    fn root_in_root(config_root: &Path) -> PathBuf {
        config_root.join(CHILD_RECORD_DIR)
    }

    /// Per-invocation child-record directory below an already-resolved config
    /// root.
    ///
    /// There is deliberately no ambient sibling: every caller either already
    /// holds the root it registered under, or is the ambient wrapper that
    /// resolved it once for the whole operation.
    pub(crate) fn children_dir_in_root(config_root: &Path, invocation_id: &str) -> PathBuf {
        Self::root_in_root(config_root).join(paths::sanitize_path_segment(invocation_id))
    }

    /// One child record below an already-resolved config root.
    pub(crate) fn record_path_in_root(
        config_root: &Path,
        invocation_id: &str,
        root_pid: u32,
    ) -> PathBuf {
        Self::children_dir_in_root(config_root, invocation_id).join(format!("{}.json", root_pid))
    }

    fn files_in_dir(dir: &Path) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for entry in entries_in_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }

    fn decode(path: &Path, content: &str) -> Result<Self> {
        serde_json::from_str(content).map_err(|e| {
            Error::validation_invalid_json(
                e,
                Some(parse_context(path)),
                Some(json_excerpt(content)),
            )
        })
    }

    fn owner_is_gone(&self) -> bool {
        !Self::process_identity_matches(self.owner_pid, self.owner_started_at.as_deref())
    }

    fn cleanup(&self) -> bool {
        if !Self::process_identity_matches(self.child.root_pid, self.root_started_at.as_deref()) {
            return false;
        }

        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            if pgid <= 0 || pgid as u32 != self.child.root_pid {
                return false;
            }
            Self::cleanup_process_group(pgid as libc::pid_t);
            return true;
        }

        false
    }

    fn process_identity_matches(pid: u32, started_at: Option<&str>) -> bool {
        if !homeboy_engine_primitives::command::process_is_running(pid) {
            return false;
        }
        match (started_at, Self::process_started_at(pid)) {
            (Some(expected), Some(actual)) => expected == actual,
            (Some(_), None) => false,
            (None, _) => true,
        }
    }

    pub(crate) fn process_started_at(pid: u32) -> Option<String> {
        let output = std::process::Command::new("ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let started = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!started.is_empty()).then_some(started)
    }

    #[cfg(unix)]
    fn cleanup_process_group(pgid: libc::pid_t) {
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
        std::thread::sleep(CHILD_CLEANUP_GRACE);
        if homeboy_engine_primitives::command::process_group_is_running(pgid as u32)
            .unwrap_or(false)
        {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod audit_coverage_tests {
    use super::*;
    use crate::test_support::with_isolated_home;

    #[test]
    fn child_record_paths_sanitize_invocation_id() {
        with_isolated_home(|_| {
            let config_root = crate::paths::homeboy().expect("config root");
            let dir = InvocationChildRecord::children_dir_in_root(&config_root, "inv/../audit");
            let path =
                InvocationChildRecord::record_path_in_root(&config_root, "inv/../audit", 1234);

            assert!(dir.ends_with("inv____audit"));
            assert_eq!(
                path.file_name().and_then(|name| name.to_str()),
                Some("1234.json")
            );
            assert!(path.starts_with(&dir));
        });
    }

    #[test]
    fn released_child_records_leave_no_invocation_folder() {
        let root = tempfile::tempdir().expect("isolated config root");
        let dir = InvocationChildRecord::children_dir_in_root(root.path(), "release");
        let register = |pid| {
            register_child_process_in_root(root.path(), "release", pid, None, "test".to_string())
                .expect("register child")
        };
        let first = register(std::process::id());
        assert!(first.path.is_file());
        drop(first);
        assert!(!dir.exists(), "a lone record should leave no directory");

        let first = register(std::process::id());
        let second = register(u32::MAX);
        let first_path = first.path.clone();
        drop(first);
        assert!(!first_path.exists());
        assert!(second.path.is_file(), "the other record should remain");
        drop(second);
        assert!(!dir.exists(), "the last record should leave no directory");
    }

    #[test]
    fn sweep_removes_empty_invocation_folders_but_keeps_live_records() {
        let root = tempfile::tempdir().expect("isolated config root");
        let empty_dirs = ["empty-one", "empty-two"]
            .map(|id| InvocationChildRecord::children_dir_in_root(root.path(), id));
        for dir in &empty_dirs {
            fs::create_dir_all(dir).expect("create empty invocation directory");
        }
        let live = register_child_process_in_root(
            root.path(),
            "live",
            std::process::id(),
            None,
            "test".to_string(),
        )
        .expect("register live child");

        assert_eq!(cleanup_stale_child_records_in_root(root.path()).unwrap(), 0);
        assert!(empty_dirs.iter().all(|dir| !dir.exists()));
        assert!(live.path.is_file());
    }

    #[test]
    fn child_registration_succeeds_during_repeated_sweeps() {
        let root = tempfile::tempdir().expect("isolated config root");
        let root = root.path();
        let pid = std::process::id();
        let dir = InvocationChildRecord::children_dir_in_root(root, "concurrent");
        let (swept_tx, swept_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
            let sweeper = scope.spawn(move || {
                assert_eq!(cleanup_stale_child_records_in_root(root).unwrap(), 0);
                swept_tx.send(()).unwrap();
                while done_rx.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty) {
                    assert_eq!(cleanup_stale_child_records_in_root(root).unwrap(), 0);
                }
            });
            swept_rx.recv().expect("sweeper started");
            for _ in 0..32 {
                // Give the sweep an empty folder to contend for each time.
                fs::create_dir_all(&dir).expect("create empty invocation directory");
                let guard = register_child_process_in_root(
                    root,
                    "concurrent",
                    pid,
                    None,
                    "test".to_string(),
                )
                .expect("register during sweep");
                assert!(guard.path.is_file());
            }
            drop(done_tx);
            sweeper.join().expect("concurrent sweeps succeed");
        });
        assert!(!dir.exists());
    }

    #[test]
    fn test_process_started_at_handles_current_and_missing_processes() {
        assert!(InvocationChildRecord::process_started_at(std::process::id()).is_some());
        assert!(InvocationChildRecord::process_started_at(u32::MAX).is_none());
    }
}
