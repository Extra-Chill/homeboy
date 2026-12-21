use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR missing"));
    let root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("product identity must be nested below the workspace root");
    let manifest = root.join("Cargo.toml");

    println!("cargo:rerun-if-changed=../../Cargo.toml");
    let version = root_package_version(&manifest);
    println!("cargo:rustc-env=HOMEBOY_PRODUCT_VERSION={version}");
    println!("cargo:rerun-if-env-changed=HOMEBOY_PRODUCT_GIT_COMMIT");
    println!("cargo:rerun-if-env-changed=HOMEBOY_PRODUCT_GIT_DIRTY");
    emit_git_identity(root, &format!("v{version}"));
}

fn root_package_version(manifest: &Path) -> String {
    let manifest = fs::read_to_string(manifest).expect("read root Cargo.toml");
    let package = manifest
        .split("[package]")
        .nth(1)
        .expect("root Cargo.toml must contain [package]");
    package
        .lines()
        .find_map(|line| line.trim().strip_prefix("version = "))
        .and_then(|value| value.trim_matches('"').split('"').next())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .expect("root Cargo.toml [package] must contain a version")
}

/// Declare a `rerun-if-changed` dependency only when the path exists.
///
/// Cargo treats a declared `rerun-if-changed` path that is *missing* as a
/// permanent dirty signal: the build script re-runs on every single cargo
/// invocation, and every crate that depends on this one rebuilds with it.
/// Because `homeboy-paths` and `homeboy-core` both depend on
/// `homeboy-product-identity`, one missing path rebuilds all 29 workspace
/// crates every time -- while third-party dependencies stay `Fresh`.
///
/// Git paths are conditional by nature (`packed-refs` exists only after a
/// repack, a notes ref exists only once notes are fetched), so every git path
/// below must go through this helper rather than `println!` directly.
fn rerun_if_changed_when_present(root: &Path, path: &Path) {
    if path.exists() {
        // Metadata inside a standalone checkout must be watched in the
        // current checkout, not at the previous gate's absolute path.
        let relative = path
            .strip_prefix(root)
            .map(|path| Path::new("../..").join(path));
        println!(
            "cargo:rerun-if-changed={}",
            relative.as_deref().unwrap_or(path).display()
        );
    }
}

fn emit_git_identity(root: &Path, release_tag: &str) {
    let git_dir = resolve_git_dir(root).unwrap_or_else(|| root.join(".git"));
    // Ask Git where each shared ref lives without resolving repository identity
    // in this build script (which runs before homeboy-core can be built).
    let git_path = |name: &str| {
        git_output(root, &["rev-parse", "--git-path", name])
            .map(|path| root.join(path))
            .unwrap_or_else(|| git_dir.join(name))
    };
    let head_path = git_dir.join("HEAD");
    rerun_if_changed_when_present(root, &head_path);
    let release_ref = format!("refs/tags/{release_tag}");
    for name in ["packed-refs", "refs/notes/homeboy-snapshot", &release_ref] {
        rerun_if_changed_when_present(root, &git_path(name));
    }
    if let Ok(head) = fs::read_to_string(head_path) {
        if let Some(reference) = head.trim().strip_prefix("ref: ") {
            rerun_if_changed_when_present(root, &git_path(reference));
        }
    }

    // `.git/index` is deliberately NOT declared. This build script runs
    // `git status --porcelain` below, which refreshes the index stat cache and
    // rewrites `.git/index` -- so declaring it makes the script dirty its own
    // input and re-run forever, exactly like a missing path would.
    //
    // The cost is that `HOMEBOY_PRODUCT_GIT_DIRTY` is only recomputed when
    // HEAD or a ref moves, not when the worktree becomes dirty. That is the
    // correct trade: a provenance stamp must never rebuild the workspace
    // because someone touched a file.

    if let Some(provenance) = synthetic_snapshot_provenance(root) {
        println!(
            "cargo:rustc-env=HOMEBOY_PRODUCT_GIT_COMMIT={}",
            provenance.commit
        );
        println!(
            "cargo:rustc-env=HOMEBOY_PRODUCT_GIT_DIRTY={}",
            provenance.dirty
        );
    } else if let Some((commit, dirty)) = source_snapshot_identity() {
        println!("cargo:rustc-env=HOMEBOY_PRODUCT_GIT_COMMIT={commit}");
        println!("cargo:rustc-env=HOMEBOY_PRODUCT_GIT_DIRTY={dirty}");
    } else {
        let commit = git_output(root, &["rev-parse", "HEAD"]);
        if let Some(commit) = &commit {
            println!("cargo:rustc-env=HOMEBOY_PRODUCT_GIT_COMMIT={commit}");
        }
        if let Some(status) = git_output(root, &["status", "--porcelain"]) {
            let dirty = !status.is_empty();
            println!("cargo:rustc-env=HOMEBOY_PRODUCT_GIT_DIRTY={dirty}");
            if commit.is_some()
                && git_output(
                    root,
                    &[
                        "rev-parse",
                        "--verify",
                        &format!("{release_ref}^{{commit}}"),
                    ],
                ) == commit
            {
                // At a release tag, invalidate this safety stamp on tracked worktree
                // edits too. Non-tag dev builds keep the cheap provenance policy above.
                if let Some(files) = git_output_raw(root, &["ls-files", "-z"]) {
                    for file in files.split_terminator('\0') {
                        println!("cargo:rerun-if-changed=../../{file}");
                    }
                    if !dirty {
                        println!("cargo:rustc-env=HOMEBOY_PRODUCT_CLEAN_RELEASE=1");
                    }
                }
            }
        }
    }
}

fn source_snapshot_identity() -> Option<(String, &'static str)> {
    let commit = env::var("HOMEBOY_PRODUCT_GIT_COMMIT").ok()?;
    let dirty = env::var("HOMEBOY_PRODUCT_GIT_DIRTY").ok()?;
    if commit.len() != 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    match dirty.as_str() {
        "false" => Some((commit, "false")),
        "true" => Some((commit, "true")),
        _ => None,
    }
}

struct SyntheticSnapshotProvenance {
    commit: String,
    dirty: bool,
}

fn synthetic_snapshot_provenance(root: &Path) -> Option<SyntheticSnapshotProvenance> {
    let head = git_output(root, &["rev-parse", "HEAD"])?;
    if git_output(root, &["rev-list", "--parents", "-n", "1", "HEAD"])?
        .split_whitespace()
        .count()
        != 1
        || git_output(root, &["show", "-s", "--format=%an <%ae>|%cn <%ce>", "HEAD"])?
            != "Homeboy Snapshot <homeboy-snapshot@localhost>|Homeboy Snapshot <homeboy-snapshot@localhost>"
        || git_output(root, &["show", "-s", "--format=%at|%ct", "HEAD"])? != "0|0"
    {
        return None;
    }
    let commit_object = git_output_raw(root, &["cat-file", "commit", "HEAD"])?;
    let (_, message) = commit_object.split_once("\n\n")?;
    let message = message.strip_suffix('\n')?;
    if message.ends_with('\n') {
        return None;
    }
    let snapshot = message.strip_prefix("Homeboy snapshot ")?;
    if !is_snapshot_identity(snapshot) {
        return None;
    }
    let note = git_output_raw(root, &["notes", "--ref=homeboy-snapshot", "show", &head])?;
    let note = note.strip_suffix('\n').unwrap_or(&note);
    if note.ends_with('\n') {
        return None;
    }
    let expected_prefix = format!("snapshot_identity={snapshot}\nsource_head=");
    let source_head = note.strip_prefix(&expected_prefix)?;
    let (source_head, dirty) = source_head.split_once("\nsource_dirty=")?;
    if source_head.len() != 40
        || !source_head
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return None;
    }
    let dirty = match dirty {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    Some(SyntheticSnapshotProvenance {
        commit: source_head.to_string(),
        dirty,
    })
}

fn is_snapshot_identity(value: &str) -> bool {
    value.len() == 25
        && value.starts_with("snapshot:")
        && value[9..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    let git_path = root.join(".git");
    if git_path.is_dir() {
        return Some(git_path);
    }

    let raw_path = fs::read_to_string(&git_path)
        .ok()?
        .trim()
        .strip_prefix("gitdir: ")?
        .trim()
        .to_string();
    let path = PathBuf::from(raw_path);
    Some(if path.is_absolute() {
        path
    } else {
        root.join(path)
    })
}

fn git_output(root: &Path, args: &[&str]) -> Option<String> {
    let output = git_output_raw(root, args)?;
    Some(output.trim().to_string())
}

fn git_output_raw(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}
