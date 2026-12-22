//! Git owns attribute matching; Cook applies it to immutable tree snapshots.
use std::io::{Seek, Write};
use std::path::Path;

use homeboy_core::{Error, Result};

fn git_with_input(
    root: &Path,
    args: &[&str],
    index: Option<&Path>,
    input: &[u8],
) -> Result<Vec<u8>> {
    if input.is_empty() {
        let env = index.map(|path| ("GIT_INDEX_FILE".into(), path.to_string_lossy().into_owned()));
        return homeboy_core::git::run_git_bytes_with_env(
            root,
            args,
            "inspect generated paths",
            env.as_slice(),
        );
    }
    // check-attr and update-index take NUL-delimited path bytes on stdin.
    let mut command = homeboy_core::git::git_command(root, args, &[]);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let io_error = |error: std::io::Error| Error::git_command_failed(error.to_string());
    let mut stdin = tempfile::tempfile().map_err(io_error)?;
    stdin.write_all(input).map_err(io_error)?;
    stdin.rewind().map_err(io_error)?;
    command.stdin(stdin);
    let output = command.output().map_err(io_error)?;
    if !output.status.success() {
        return Err(Error::git_command_failed(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

pub(super) fn paths(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
}

fn generated_in_index(root: &Path, index: &Path, paths: &[u8]) -> Result<Vec<Vec<u8>>> {
    let attrs = git_with_input(
        root,
        &[
            "check-attr",
            "--cached",
            "--stdin",
            "-z",
            "linguist-generated",
        ],
        Some(index),
        paths,
    )?;
    let fields: Vec<_> = attrs.split(|byte| *byte == 0).collect();
    Ok(fields
        .chunks_exact(3)
        .filter(|fields| matches!(fields[2], b"set" | b"true"))
        .map(|fields| fields[0].to_vec())
        .collect())
}

pub(super) fn changed_paths(root: &Path, base: &str, tree: &str, filter: &str) -> Result<Vec<u8>> {
    git_with_input(
        root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            filter,
            "-z",
            base,
            tree,
            "--",
        ],
        None,
        &[],
    )
}

pub(super) fn restore(
    root: &Path,
    source: &str,
    index: Option<&Path>,
    generated: &[Vec<u8>],
) -> Result<()> {
    let pathspecs: Vec<_> = generated
        .iter()
        .flat_map(|path| path.iter().copied().chain([0]))
        .collect();
    git_with_input(
        root,
        &[
            "--literal-pathspecs",
            "restore",
            &format!("--source={source}"),
            "--staged",
            if index.is_none() {
                "--worktree"
            } else {
                "--no-overlay"
            },
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ],
        index,
        &pathspecs,
    )?;
    Ok(())
}

/// Restore only paths tracked in the admitted tree and declared generated
/// there, never trusting changes the gate made to .gitattributes.
pub(super) fn restore_gate_generated_paths(
    root: &Path,
    expected: &str,
    actual: &str,
) -> Result<Vec<String>> {
    let changed = changed_paths(root, expected, actual, "--diff-filter=MDT")?;
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let index = homeboy_core::git::private_index(root)?;
    git_with_input(root, &["read-tree", expected], Some(index.path()), &[])?;
    let mut generated = generated_in_index(root, index.path(), &changed)?;
    // Restoring a generated file must not remove non-generated descendants
    // the gate created in its place. Leave these structural changes failing.
    let added = changed_paths(root, expected, actual, "--diff-filter=A")?;
    generated.retain(|path| {
        !paths(&added).any(|added| {
            added
                .strip_prefix(path.as_slice())
                .is_some_and(|suffix| suffix.starts_with(b"/"))
                || path
                    .strip_prefix(added)
                    .is_some_and(|suffix| suffix.starts_with(b"/"))
        })
    });
    if !generated.is_empty() {
        restore(root, expected, None, &generated)?;
    }
    Ok(generated
        .iter()
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

/// Keep generated paths at the publication base, including when the provider
/// staged or committed them. Base declarations also protect paths when the
/// provider deletes or edits the attributes file.
pub(super) fn candidate_without_generated_changes(
    root: &Path,
    base: &str,
    tree: &str,
) -> Result<String> {
    let changed = changed_paths(root, base, tree, "--diff-filter=AMDT")?;
    if changed.is_empty() {
        return Ok(tree.to_string());
    }
    let index = homeboy_core::git::private_index(root)?;
    git_with_input(root, &["read-tree", base], Some(index.path()), &[])?;
    let mut generated = generated_in_index(root, index.path(), &changed)?;
    git_with_input(root, &["read-tree", tree], Some(index.path()), &[])?;
    generated.extend(generated_in_index(root, index.path(), &changed)?);
    if generated.is_empty() {
        return Ok(tree.to_string());
    }
    generated.sort();
    generated.dedup();
    restore(root, base, Some(index.path()), &generated)?;
    let filtered = String::from_utf8_lossy(&git_with_input(
        root,
        &["write-tree"],
        Some(index.path()),
        &[],
    )?)
    .trim()
    .to_string();
    // A file/directory replacement cannot silently drop source files while
    // restoring a generated path. Refuse that candidate instead.
    let rewritten = changed_paths(root, tree, &filtered, "--diff-filter=AMDT")?;
    let remaining = changed_paths(root, base, &filtered, "--diff-filter=AMDT")?;
    if paths(&rewritten).any(|path| !is_listed(&generated, path))
        || paths(&remaining).any(|path| is_listed(&generated, path))
    {
        return Err(Error::invalid_argument(
            "candidate",
            "Cannot keep generated paths at the base without changing other candidate paths",
        ));
    }
    Ok(filtered)
}

fn is_listed(sorted_paths: &[Vec<u8>], path: &[u8]) -> bool {
    sorted_paths
        .binary_search_by(|entry| entry.as_slice().cmp(path))
        .is_ok()
}
