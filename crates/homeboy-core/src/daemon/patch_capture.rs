use homeboy_engine_primitives::content_hash;
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::observation::{ArtifactRecord, ObservationStore, RunRecord};
use crate::paths;
use crate::source_snapshot::SourceSnapshot;

/// Local `(run_id, runner_id)` identity for a captured patch run. Kept local to
/// the daemon patch-capture path so core does not depend on the agent-task
/// subsystem for this trivial borrow pair.
struct RunDispatchIdentity<'a> {
    run_id: &'a str,
    runner_id: &'a str,
}

const PATCH_CAPTURE_EXCLUDES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    ".next",
    ".turbo",
    ".cache",
];

mod git_snapshot;

const PATCH_DIFF_FLAGS: &[&str] = &[
    "--binary",
    "--full-index",
    "--no-renames",
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

pub(super) struct BaselineCapture {
    scratch: ScratchDir,
    snapshot: BaselineSnapshot,
    excludes: Vec<String>,
}

enum BaselineSnapshot {
    Git(git_snapshot::Snapshot),
    Copy(PathBuf),
}

struct ScratchDir {
    path: PathBuf,
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct PatchCaptureReport {
    source_snapshot_id: Option<String>,
    runner_id: String,
    command: Vec<String>,
    remote_path: String,
    modified_files: Vec<String>,
    patch_artifact_id: Option<String>,
    patch_artifact_path: Option<String>,
    dirty_snapshot: bool,
    baseline_missing: bool,
}

struct PatchRunInput<'a> {
    identity: RunDispatchIdentity<'a>,
    cwd: &'a str,
    command: &'a [String],
    source_snapshot: Option<&'a SourceSnapshot>,
    report: &'a PatchCaptureReport,
    patch_artifact_path: Option<&'a Path>,
    artifact_id: &'a str,
    exit_code: i32,
}

pub(super) fn capture_baseline(
    cwd: &str,
    source_snapshot: Option<&SourceSnapshot>,
) -> Result<BaselineCapture> {
    let artifact_root = paths::artifact_root()?;
    capture_baseline_in_root(&artifact_root, cwd, source_snapshot)
}

/// [`capture_baseline`] against an explicitly injected artifact root.
pub(super) fn capture_baseline_in_root(
    artifact_root: &Path,
    cwd: &str,
    source_snapshot: Option<&SourceSnapshot>,
) -> Result<BaselineCapture> {
    let cwd_path = Path::new(cwd);
    if !cwd_path.is_dir() {
        return Err(Error::validation_invalid_argument(
            "cwd",
            "patch capture requires an existing directory baseline",
            Some(cwd.to_string()),
            None,
        ));
    }
    let scratch = create_scratch_dir_in_root(artifact_root, "baseline")?;
    let excludes = source_snapshot
        .map(|snapshot| snapshot.sync_excludes.clone())
        .unwrap_or_default();
    let snapshot = if crate::git::repo_root(cwd_path).is_some() {
        BaselineSnapshot::Git(git_snapshot::Snapshot::capture(
            cwd_path,
            &scratch.path,
            &excludes,
        )?)
    } else {
        let path = scratch.path.join("baseline");
        copy_dir_filtered(cwd_path, &path, cwd_path, &excludes)?;
        BaselineSnapshot::Copy(path)
    };
    Ok(BaselineCapture {
        scratch,
        snapshot,
        excludes,
    })
}

pub(super) fn capture_patch_report(
    job_id: uuid::Uuid,
    runner_id: &str,
    cwd: &str,
    command: &[String],
    source_snapshot: Option<&SourceSnapshot>,
    baseline: &BaselineCapture,
    exit_code: i32,
) -> Result<PatchCaptureReport> {
    let artifact_root = paths::artifact_root()?;
    capture_patch_report_in_root(
        &artifact_root,
        job_id,
        runner_id,
        cwd,
        command,
        source_snapshot,
        baseline,
        exit_code,
    )
}

/// [`capture_patch_report`] against an explicitly injected artifact root.
///
/// The scratch directory and the published `.diff` artifact come from one
/// resolution, so the path recorded in the run record names the same
/// installation the diff was computed in.
#[allow(
    clippy::too_many_arguments,
    reason = "Mirrors capture_patch_report with the artifact root made explicit."
)]
pub(super) fn capture_patch_report_in_root(
    artifact_root: &Path,
    job_id: uuid::Uuid,
    runner_id: &str,
    cwd: &str,
    command: &[String],
    source_snapshot: Option<&SourceSnapshot>,
    baseline: &BaselineCapture,
    exit_code: i32,
) -> Result<PatchCaptureReport> {
    let (patch, modified_files) = capture_delta(Path::new(cwd), baseline)?;
    let run_id = format!("runner-exec-{job_id}");
    let artifact_id = format!("runner-fix-patch-{job_id}");
    let patch_artifact_path = if patch.trim().is_empty() {
        None
    } else {
        Some(write_patch_artifact_in_root(
            artifact_root,
            &run_id,
            &artifact_id,
            &patch,
        )?)
    };
    let patch_artifact_path_string = patch_artifact_path
        .as_ref()
        .map(|path| path.display().to_string());
    let report = PatchCaptureReport {
        source_snapshot_id: source_snapshot.map(|snapshot| snapshot.snapshot_hash.clone()),
        runner_id: runner_id.to_string(),
        command: command.to_vec(),
        remote_path: cwd.to_string(),
        modified_files,
        patch_artifact_id: patch_artifact_path.as_ref().map(|_| artifact_id.clone()),
        patch_artifact_path: patch_artifact_path_string,
        dirty_snapshot: source_snapshot
            .map(|snapshot| snapshot.dirty)
            .unwrap_or(false),
        baseline_missing: false,
    };
    persist_patch_run(PatchRunInput {
        identity: RunDispatchIdentity {
            run_id: &run_id,
            runner_id,
        },
        cwd,
        command,
        source_snapshot,
        report: &report,
        patch_artifact_path: patch_artifact_path.as_deref(),
        artifact_id: &artifact_id,
        exit_code,
    })?;
    Ok(report)
}

fn create_scratch_dir_in_root(artifact_root: &Path, label: &str) -> Result<ScratchDir> {
    let path = artifact_root
        .join("_scratch")
        .join(format!("patch-{label}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&path).map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some(format!("create scratch directory {}", path.display())),
        )
    })?;
    let mut scratch = ScratchDir { path };
    scratch.path = scratch.path.canonicalize().map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some(format!("resolve {}", scratch.path.display())),
        )
    })?;
    Ok(scratch)
}

fn write_patch_artifact_in_root(
    artifact_root: &Path,
    run_id: &str,
    artifact_id: &str,
    patch: &str,
) -> Result<PathBuf> {
    let path = artifact_root
        .join(run_id)
        .join(format!("{artifact_id}.diff"));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            Error::internal_io(
                err.to_string(),
                Some(format!("create {}", parent.display())),
            )
        })?;
    }
    fs::write(&path, patch).map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some(format!("write patch artifact {}", path.display())),
        )
    })?;
    Ok(path)
}

fn persist_patch_run(input: PatchRunInput<'_>) -> Result<()> {
    let store = ObservationStore::open_initialized()?;
    let now = chrono::Utc::now().to_rfc3339();
    let run = RunRecord {
        id: input.identity.run_id.to_string(),
        kind: "runner-exec".to_string(),
        component_id: None,
        started_at: now.clone(),
        finished_at: Some(now.clone()),
        status: if input.exit_code == 0 { "pass" } else { "fail" }.to_string(),
        command: Some(input.command.join(" ")),
        cwd: Some(input.cwd.to_string()),
        homeboy_version: Some(crate::build_identity::current().version),
        git_sha: input
            .source_snapshot
            .and_then(|snapshot| snapshot.git_sha.clone()),
        rig_id: None,
        metadata_json: json!({
            "lab": {
                "runner_id": input.identity.runner_id,
                "source_snapshot": input.source_snapshot,
                "patch": input.report,
            }
        }),
    };
    if store.get_run(input.identity.run_id)?.is_none() {
        store.import_run(&run)?;
    }
    if let Some(path) = input.patch_artifact_path {
        let bytes = fs::read(path).map_err(|err| {
            Error::internal_io(err.to_string(), Some(format!("read {}", path.display())))
        })?;
        let artifact = ArtifactRecord {
            id: input.artifact_id.to_string(),
            run_id: input.identity.run_id.to_string(),
            kind: "lab_fix_patch".to_string(),
            artifact_type: "file".to_string(),
            path: path.display().to_string(),
            url: None,
            public_url: None,
            viewer_url: None,
            viewer_links: Vec::new(),
            sha256: Some(content_hash::sha256_hex(&bytes)),
            size_bytes: i64::try_from(bytes.len()).ok(),
            mime: Some("text/x-diff".to_string()),
            metadata_json: serde_json::json!({}),
            created_at: now,
        };
        if store.get_artifact(input.artifact_id)?.is_none() {
            store.import_artifact(&artifact)?;
        }
    }
    Ok(())
}

fn capture_delta(cwd: &Path, baseline: &BaselineCapture) -> Result<(String, Vec<String>)> {
    let BaselineCapture {
        scratch,
        snapshot,
        excludes,
    } = baseline;
    match snapshot {
        BaselineSnapshot::Git(snapshot) => snapshot.diff(cwd, &scratch.path, excludes),
        BaselineSnapshot::Copy(path) => {
            let after = scratch.path.join("after");
            copy_dir_filtered(cwd, &after, cwd, excludes)?;
            Ok((
                normalized_no_index_diff(path, &after)?,
                no_index_modified_files(path, &after)?,
            ))
        }
    }
}

fn normalized_no_index_diff(baseline: &Path, after: &Path) -> Result<String> {
    let output = crate::git::run_git_output(
        std::path::Path::new("."),
        &["diff", "--no-index"]
            .into_iter()
            .chain(PATCH_DIFF_FLAGS.iter().copied())
            .chain(["--"])
            .map(std::ffi::OsString::from)
            .chain(
                [baseline]
                    .into_iter()
                    .map(std::ffi::OsString::from)
                    .chain([after].into_iter().map(std::ffi::OsString::from)),
            )
            .collect::<Vec<_>>(),
        "git",
    )
    .map_err(|err| {
        Error::internal_io(err.to_string(), Some("run git diff --no-index".to_string()))
    })?;
    let code = output.status.code().unwrap_or(1);
    if code > 1 {
        return Err(Error::internal_unexpected(format!(
            "git diff --no-index failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(normalize_patch_paths(
        &String::from_utf8_lossy(&output.stdout),
        baseline,
        after,
    ))
}

fn no_index_modified_files(baseline: &Path, after: &Path) -> Result<Vec<String>> {
    let output = crate::git::run_git_output(
        std::path::Path::new("."),
        &[
            "diff",
            "--no-index",
            "--no-renames",
            "--name-status",
            "-z",
            "--",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .chain(
            [baseline]
                .into_iter()
                .map(std::ffi::OsString::from)
                .chain([after].into_iter().map(std::ffi::OsString::from)),
        )
        .collect::<Vec<_>>(),
        "git",
    )
    .map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some("run git diff --name-status".to_string()),
        )
    })?;
    let code = output.status.code().unwrap_or(1);
    if code > 1 {
        return Err(Error::internal_unexpected(format!(
            "git diff --name-status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let mut files = BTreeSet::new();
    let names = String::from_utf8_lossy(&output.stdout);
    // Without renames each record is a status/path pair. Unlike --name-only,
    // --name-status includes the old path for deletions.
    let mut fields = names.split_terminator('\0');
    while let (Some(_status), Some(name)) = (fields.next(), fields.next()) {
        let path = Path::new(name);
        let relative = path
            .strip_prefix(after)
            .or_else(|_| path.strip_prefix(baseline))
            .unwrap_or(path)
            .to_string_lossy()
            .trim_start_matches('/')
            .to_string();
        if !relative.is_empty() {
            files.insert(relative);
        }
    }
    Ok(files.into_iter().collect())
}

fn normalize_patch_paths(patch: &str, baseline: &Path, after: &Path) -> String {
    let baseline = baseline.to_string_lossy();
    let baseline = baseline.trim_start_matches('/');
    let after = after.to_string_lossy();
    let after = after.trim_start_matches('/');
    patch
        .split_inclusive('\n')
        .map(|line| {
            if line.starts_with("diff --git ")
                || line.starts_with("--- ")
                || line.starts_with("+++ ")
            {
                // For additions and deletions no-index uses the side that
                // exists for *both* paths in the diff header.
                line.replace(&format!("a/{baseline}/"), "a/")
                    .replace(&format!("a/{after}/"), "a/")
                    .replace(&format!("b/{baseline}/"), "b/")
                    .replace(&format!("b/{after}/"), "b/")
            } else {
                line.to_string()
            }
        })
        .collect()
}

fn copy_dir_filtered(source: &Path, target: &Path, root: &Path, excludes: &[String]) -> Result<()> {
    fs::create_dir_all(target).map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some(format!("create {}", target.display())),
        )
    })?;
    for entry in fs::read_dir(source).map_err(|err| {
        Error::internal_io(err.to_string(), Some(format!("read {}", source.display())))
    })? {
        let entry = entry.map_err(|err| {
            Error::internal_io(err.to_string(), Some("read directory entry".to_string()))
        })?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let relative = source_path_relative(root, &entry.path());
        if PATCH_CAPTURE_EXCLUDES.contains(&name_str) || is_excluded(&relative, excludes) {
            continue;
        }
        let source_path = entry.path();
        let target_path = target.join(&name);
        let metadata = entry.metadata().map_err(|err| {
            Error::internal_io(
                err.to_string(),
                Some(format!("read metadata {}", source_path.display())),
            )
        })?;
        if metadata.is_dir() {
            copy_dir_filtered(&source_path, &target_path, root, excludes)?;
        } else if metadata.is_file() {
            fs::copy(&source_path, &target_path).map_err(|err| {
                Error::internal_io(
                    err.to_string(),
                    Some(format!("copy {}", source_path.display())),
                )
            })?;
        }
    }
    Ok(())
}

fn source_path_relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn is_excluded(path: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|pattern| {
        let pattern = pattern.trim_matches('/');
        !pattern.is_empty()
            && (path == pattern
                || path
                    .strip_prefix(pattern)
                    .is_some_and(|suffix| suffix.starts_with('/'))
                || glob_match::glob_match(pattern, path))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::HomeGuard;

    #[test]
    fn capture_baseline_filters_large_generated_directories() {
        let _home = HomeGuard::new();
        let workspace = tempfile::tempdir().expect("workspace");
        fs::write(workspace.path().join("file.txt"), "tracked\n").expect("file");
        fs::create_dir(workspace.path().join("target")).expect("target dir");
        fs::write(
            workspace.path().join("target").join("ignored.txt"),
            "ignored\n",
        )
        .expect("ignored file");

        let baseline =
            capture_baseline(&workspace.path().display().to_string(), None).expect("baseline");

        let BaselineSnapshot::Copy(path) = baseline.snapshot else {
            panic!("non-Git workspace must use copy capture");
        };
        assert!(path.join("file.txt").exists());
        assert!(!path.join("target").exists());
    }

    #[cfg(unix)]
    #[test]
    fn git_capture_matches_copy_delta() {
        use crate::test_support::run_git_command as git;
        use std::os::unix::fs::PermissionsExt;

        for (case, expected) in [
            ("edit", vec!["dirty.txt"]),
            ("add", vec!["new file.txt"]),
            ("delete", vec!["dirty.txt", "untracked.txt"]),
            ("mode", vec!["dirty.txt"]),
            ("binary", vec!["untracked.txt"]),
            ("excluded", vec![]),
        ] {
            let root = tempfile::tempdir().expect("root");
            git(root.path(), &["init", "--quiet"]);
            // Capture from a component subdirectory, on an unborn branch with
            // a staged version that differs from the actual baseline.
            let cwd = root.path().join("component");
            fs::create_dir(&cwd).unwrap();
            fs::write(root.path().join("outside.txt"), "outside baseline\n").unwrap();
            fs::write(cwd.join("dirty.txt"), "staged\n").unwrap();
            git(&cwd, &["add", "dirty.txt"]);
            fs::write(cwd.join("dirty.txt"), "dirty baseline\n").unwrap();
            fs::write(cwd.join("untracked.txt"), "untracked baseline\n").unwrap();
            fs::write(cwd.join(".gitignore"), "ignored.txt\n").unwrap();
            fs::create_dir_all(cwd.join("nested/vendor")).unwrap();
            fs::create_dir_all(cwd.join("custom-cache")).unwrap();
            let index = root.path().join(".git/index");
            let index_before = fs::read(&index).unwrap();
            let mut source =
                crate::source_snapshot::existing_remote("lab", "/runner/workspace", None);
            source.sync_excludes = vec!["custom-*".into()];

            let artifacts = tempfile::tempdir().unwrap();
            let baseline =
                capture_baseline_in_root(artifacts.path(), cwd.to_str().unwrap(), Some(&source))
                    .unwrap();
            assert!(matches!(baseline.snapshot, BaselineSnapshot::Git(_)));
            assert!(!baseline.scratch.path.join("baseline").exists());

            let copy_scratch = create_scratch_dir_in_root(artifacts.path(), "copy").unwrap();
            let copy_path = copy_scratch.path.join("before");
            let mut copy_excludes = source.sync_excludes.clone();
            copy_excludes.push("ignored.txt".into());
            copy_dir_filtered(&cwd, &copy_path, &cwd, &copy_excludes).unwrap();
            let copy = BaselineCapture {
                scratch: copy_scratch,
                snapshot: BaselineSnapshot::Copy(copy_path),
                excludes: copy_excludes,
            };

            match case {
                "edit" => fs::write(cwd.join("dirty.txt"), "edited\n").unwrap(),
                "add" => fs::write(cwd.join("new file.txt"), "added\n").unwrap(),
                "delete" => {
                    fs::remove_file(cwd.join("dirty.txt")).unwrap();
                    fs::remove_file(cwd.join("untracked.txt")).unwrap();
                }
                "mode" => {
                    fs::set_permissions(cwd.join("dirty.txt"), fs::Permissions::from_mode(0o755))
                        .unwrap()
                }
                "binary" => fs::write(cwd.join("untracked.txt"), b"\0binary\0").unwrap(),
                "excluded" => {
                    for path in [
                        "ignored.txt",
                        "nested/vendor/new.txt",
                        "custom-cache/new.txt",
                    ] {
                        fs::write(cwd.join(path), "excluded\n").unwrap();
                    }
                }
                _ => unreachable!(),
            }
            fs::write(root.path().join("outside.txt"), "outside edit\n").unwrap();
            let (patch, paths) = capture_delta(&cwd, &baseline).unwrap();
            let copy_delta = capture_delta(&cwd, &copy).unwrap();
            assert_eq!(paths, expected, "{case}");
            assert_eq!((patch, paths), copy_delta, "{case}");
            assert_eq!(fs::read(&index).unwrap(), index_before, "{case}");
        }
    }

    #[test]
    fn capture_patch_report_records_diff_artifact() {
        let _home = HomeGuard::new();
        let workspace = tempfile::tempdir().expect("workspace");
        fs::write(workspace.path().join("file.txt"), "before\n").expect("before");
        let baseline =
            capture_baseline(&workspace.path().display().to_string(), None).expect("baseline");
        fs::write(workspace.path().join("file.txt"), "after\n").expect("after");
        let job_id = uuid::Uuid::new_v4();
        let command = vec!["sh".to_string(), "-c".to_string(), "true".to_string()];

        let report = capture_patch_report(
            job_id,
            "lab-local",
            &workspace.path().display().to_string(),
            &command,
            None,
            &baseline,
            0,
        )
        .expect("patch report");

        assert_eq!(report.modified_files, vec!["file.txt".to_string()]);
        let artifact_path = report.patch_artifact_path.expect("artifact path");
        let patch_body = fs::read_to_string(artifact_path).expect("patch body");
        assert!(patch_body.contains("-before"));
        assert!(patch_body.contains("+after"));
    }

    #[test]
    fn capture_patch_report_excludes_staged_excludes() {
        let _home = HomeGuard::new();
        let workspace = tempfile::tempdir().expect("workspace");
        fs::create_dir_all(workspace.path().join("docs")).expect("docs");
        fs::write(workspace.path().join("tracked.txt"), "before\n").expect("tracked");
        fs::write(workspace.path().join("docs/superpowers"), "before\n").expect("excluded");
        let snapshot = crate::source_snapshot::existing_remote("lab", "/runner/workspace", None);
        let snapshot = SourceSnapshot {
            sync_excludes: vec!["docs/superpowers".to_string()],
            ..snapshot
        };
        let baseline = capture_baseline(&workspace.path().display().to_string(), Some(&snapshot))
            .expect("baseline");
        fs::write(workspace.path().join("tracked.txt"), "after\n").expect("tracked change");
        fs::write(workspace.path().join("docs/superpowers"), "after\n").expect("excluded change");

        let report = capture_patch_report(
            uuid::Uuid::new_v4(),
            "lab",
            &workspace.path().display().to_string(),
            &["true".to_string()],
            Some(&snapshot),
            &baseline,
            0,
        )
        .expect("patch report");

        assert_eq!(report.modified_files, vec!["tracked.txt".to_string()]);
    }
}
