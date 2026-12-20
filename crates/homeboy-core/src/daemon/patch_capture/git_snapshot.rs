use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Output;

use super::{is_excluded, PATCH_CAPTURE_EXCLUDES, PATCH_DIFF_FLAGS};
use crate::error::{Error, Result};
use crate::git;

pub(super) struct Snapshot {
    tree: String,
    object_env: Vec<(String, String)>,
}

impl Snapshot {
    pub(super) fn capture(cwd: &Path, scratch: &Path, excludes: &[String]) -> Result<Self> {
        let objects = scratch.join("objects");
        fs::create_dir(&objects).map_err(|err| io_error("create", &objects, err))?;
        let existing = git_output(
            cwd,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ],
            &[],
        )?;
        let existing = String::from_utf8_lossy(&existing);
        // Reuse existing blobs without leaving dirty-worktree blobs in the real
        // object store. Both trees and any new blobs live only for this exec.
        let object_env = vec![
            (
                "GIT_OBJECT_DIRECTORY".into(),
                objects.to_string_lossy().into_owned(),
            ),
            (
                "GIT_ALTERNATE_OBJECT_DIRECTORIES".into(),
                format!(
                    "\"{}\"",
                    existing
                        .strip_suffix('\n')
                        .unwrap_or(&existing)
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"")
                ),
            ),
        ];
        let tree = snapshot_tree(cwd, scratch, "baseline", excludes, &object_env)?;
        Ok(Self { tree, object_env })
    }

    pub(super) fn diff(
        &self,
        cwd: &Path,
        scratch: &Path,
        excludes: &[String],
    ) -> Result<(String, Vec<String>)> {
        let after = snapshot_tree(cwd, scratch, "after", excludes, &self.object_env)?;
        let trees = [self.tree.as_str(), after.as_str(), "--"];
        let mut args = vec!["diff", "--relative", "--no-exit-code", "--no-color"];
        args.extend(PATCH_DIFF_FLAGS);
        args.extend(trees);
        let patch = git_output(cwd, &args, &self.object_env)?;
        let mut args = vec![
            "diff",
            "--relative",
            "--no-exit-code",
            "--no-renames",
            "--name-only",
            "-z",
        ];
        args.extend(trees);
        let names = git_output(cwd, &args, &self.object_env)?;
        let names: BTreeSet<_> = nul_paths(&names)
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect();
        Ok((
            String::from_utf8_lossy(&patch).into_owned(),
            names.into_iter().collect(),
        ))
    }
}

fn snapshot_tree(
    cwd: &Path,
    scratch: &Path,
    label: &str,
    excludes: &[String],
    object_env: &[(String, String)],
) -> Result<String> {
    // Enumerate with the real index so tracked files still count when ignored,
    // and staged additions count even on an unborn branch. Read contents and
    // modes from the working tree, not from the index or HEAD.
    let paths = git_output(
        cwd,
        &[
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "--deduplicate",
            "-z",
            "--",
            ".",
        ],
        &[],
    )?;
    let mut selected = Vec::new();
    for path in nul_paths(&paths) {
        let relative = String::from_utf8_lossy(path);
        if relative.ends_with('/')
            || relative
                .split('/')
                .any(|part| PATCH_CAPTURE_EXCLUDES.contains(&part))
            || relative
                .match_indices('/')
                .map(|(i, _)| &relative[..i])
                .chain([relative.as_ref()])
                .any(|part| is_excluded(part, excludes))
        {
            continue;
        }
        // A tracked file can have been replaced by a directory. Skip that
        // index entry; ls-files already enumerates its eligible children.
        if fs::symlink_metadata(cwd.join(relative.as_ref())).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        selected.extend_from_slice(path);
        selected.push(0);
    }
    // Feed NUL-separated paths without command-line size limits or shell quoting.
    let path_list = scratch.join(format!("{label}.paths"));
    fs::write(&path_list, selected).map_err(|err| io_error("write", &path_list, err))?;
    let input = fs::File::open(&path_list).map_err(|err| io_error("open", &path_list, err))?;
    let mut env = object_env.to_vec();
    env.push((
        "GIT_INDEX_FILE".into(),
        scratch
            .join(format!("{label}.index"))
            .to_string_lossy()
            .into_owned(),
    ));
    let args = [
        "-c",
        "core.filemode=true",
        "-c",
        "core.splitIndex=false",
        "update-index",
        "--add",
        "--remove",
        "--replace",
        "-z",
        "--stdin",
    ];
    let mut command = git::git_command(cwd, &args, &env);
    command.stdin(input);
    homeboy_engine_primitives::command::isolate_process_tree(&mut command);
    let output = command.output().map_err(|err| {
        Error::internal_io(
            err.to_string(),
            Some("run git update-index for patch capture".into()),
        )
    })?;
    checked_output("update-index", output)?;
    let tree = git_output(cwd, &["write-tree"], &env)?;
    Ok(String::from_utf8_lossy(&tree).trim().to_string())
}

fn nul_paths(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
}

fn git_output(cwd: &Path, args: &[&str], env: &[(String, String)]) -> Result<Vec<u8>> {
    checked_output(
        args[0],
        git::run_git_output_with_env(cwd, args, "patch capture", env)?,
    )
}

fn checked_output(operation: &str, output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        return Err(Error::internal_unexpected(format!(
            "git {operation} failed during patch capture: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(output.stdout)
}

fn io_error(operation: &str, path: &Path, error: std::io::Error) -> Error {
    Error::internal_io(
        error.to_string(),
        Some(format!("{operation} {}", path.display())),
    )
}
