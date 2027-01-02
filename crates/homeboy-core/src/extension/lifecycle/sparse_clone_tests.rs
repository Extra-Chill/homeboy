use super::sparse_clone::{
    checkout_pinned_extensions, clone_extension, clone_ids_with_runner, clone_with_history,
    clone_with_runner,
};
use homeboy_core::{error::Error, git};
use std::path::Path;

fn git_run(cwd: &Path, args: &[&str]) -> String {
    git::run_git(cwd, args, "test fixture").unwrap()
}

fn fixture() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    git_run(root, &["init", "--quiet"]);
    git_run(root, &["config", "user.name", "Test"]);
    git_run(root, &["config", "user.email", "test@example.com"]);
    git_run(root, &["config", "uploadpack.allowFilter", "true"]);
    git_run(root, &["config", "uploadpack.allowAnyFilter", "true"]);
    for (path, data) in [
        (
            "extensions/homeboy-extension-root.json",
            r#"{"shared_assets":["shared"]}"#,
        ),
        (
            "extensions/wordpress/wordpress.json",
            r#"{"id":"wordpress","name":"WordPress","version":"1.0.0"}"#,
        ),
        ("extensions/shared/helper.sh", "shared asset"),
        ("extensions/other/other.json", "{}"),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    std::fs::create_dir_all(root.join("crates/unrelated/src")).unwrap();
    std::fs::write(
        root.join("crates/unrelated/src/large"),
        vec![b'x'; 2 * 1024 * 1024],
    )
    .unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "--quiet", "-m", "fixture"]);
    for message in ["second", "third"] {
        git_run(root, &["commit", "--quiet", "--allow-empty", "-m", message]);
    }
    repo
}

#[test]
fn batch_sparse_clone_fetches_once_for_every_requested_extension() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("clone");
    let sha = "b".repeat(40);
    let mut calls = Vec::new();
    clone_ids_with_runner(
        "https://example.com/repo.git",
        &target,
        Some(&sha),
        &["wordpress", "other"],
        |_, args| {
            calls.push(args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>());
            Ok(match args[0] {
                "rev-parse" => format!("{sha}\n"),
                "ls-tree" => "extensions/homeboy-extension-root.json\0extensions/wordpress/wordpress.json\0extensions/other/other.json\0".to_string(),
                "show" => r#"{"shared_assets":["shared"]}"#.to_string(),
                _ => String::new(),
            })
        },
    )
    .unwrap();
    let fetches = calls.iter().filter(|call| call[0] == "fetch").count();
    assert_eq!(fetches, 1);
    // The shared root manifest is read once, not once per extension.
    assert_eq!(calls.iter().filter(|call| call[0] == "show").count(), 1);
    let sparse = calls
        .iter()
        .find(|call| call[0] == "sparse-checkout")
        .unwrap();
    assert_eq!(
        sparse[4..],
        [
            "extensions/wordpress",
            "extensions/shared",
            "extensions/other"
        ]
    );
}

#[test]
fn sparse_clone_full_sha_fetches_and_checks_out_resolved_commit() {
    for length in [40, 64] {
        let sha = "a".repeat(length);
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("clone");
        let target_path = target.to_string_lossy();
        let init = if length == 64 {
            vec!["init", "--object-format=sha256", &target_path]
        } else {
            vec!["init", &target_path]
        };
        let manifest = format!("{sha}:extensions/homeboy-extension-root.json");
        let expected = [
            init,
            vec!["remote", "add", "origin", "https://example.com/repo.git"],
            vec!["fetch", "--depth=1", "--filter=blob:none", "origin", &sha],
            vec!["rev-parse", "--verify", "FETCH_HEAD"],
            vec!["ls-tree", "-r", "--name-only", "-z", &sha],
            vec!["show", &manifest],
            vec![
                "sparse-checkout",
                "set",
                "--cone",
                "--",
                "extensions/wordpress",
            ],
            vec!["checkout", "--quiet", &sha],
        ];
        let mut calls = Vec::new();
        clone_with_runner("https://example.com/repo.git", &target, Some(&sha), "wordpress", |cwd, args| {
            assert_eq!(cwd, if calls.is_empty() { Path::new(".") } else { &target });
            calls.push(args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>());
            Ok(match args[0] {
                "rev-parse" => format!("{sha}\n"),
                "ls-tree" => "extensions/homeboy-extension-root.json\0extensions/wordpress/wordpress.json\0".into(),
                "show" => "{}".into(),
                _ => String::new(),
            })
        }).unwrap();
        assert_eq!(calls, expected);
    }
}

#[test]
fn sparse_checkout_survives_unavailable_old_tree() {
    let repo = fixture();
    let target = git::head_sha(repo.path()).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let checkout = scratch.path().join("checkout");
    let source = format!("file://{}", repo.path().display());
    let missing = "1".repeat(target.len());
    clone_with_history(
        &source,
        &checkout,
        Some(&target),
        &["wordpress"],
        &[&missing, "12345678"],
    )
    .unwrap();
    assert_eq!(git::head_sha(&checkout).as_deref(), Some(target.as_str()));
    assert!(checkout
        .join("extensions/wordpress/wordpress.json")
        .is_file());
    assert!(!checkout.join("crates").exists());
}

#[test]
fn sparse_nested_clone_never_checks_out_unrelated_trees() {
    let repo = fixture();
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("clone");
    let bare = temp.path().join("source.git");
    git_run(
        temp.path(),
        &[
            "clone",
            "--bare",
            repo.path().to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    git_run(&bare, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", bare.display());
    clone_with_runner(&url, &target, None, "wordpress", |cwd, args| {
        let result = git::run_git(cwd, args, "test sparse stage");
        assert!(
            !target.join("crates").exists(),
            "unrelated checkout during {args:?}"
        );
        result
    })
    .unwrap();
    assert_eq!(
        git_run(&target, &["rev-parse", "--is-shallow-repository"]).trim(),
        "true"
    );
    assert!(target.join("extensions/wordpress/wordpress.json").is_file());
    assert!(target.join("extensions/shared/helper.sh").is_file());
    assert!(target
        .join("extensions/homeboy-extension-root.json")
        .is_file());
    assert!(!target.join("extensions/other").exists());
    let patterns = std::fs::read_to_string(target.join(".git/info/sparse-checkout")).unwrap();
    assert!(patterns.contains("/extensions/wordpress/"));
    assert!(patterns.contains("/extensions/shared/"));
    assert_eq!(
        git_run(&target, &["config", "remote.origin.promisor"]).trim(),
        "true"
    );
}

#[test]
fn sparse_clone_non_tip_commit_sha_uses_shallow_fetch() {
    let repo = fixture();
    let revision = git_run(repo.path(), &["rev-parse", "HEAD~1"]);
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("clone");
    let bare = temp.path().join("source.git");
    git_run(
        temp.path(),
        &[
            "clone",
            "--bare",
            repo.path().to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    git_run(&bare, &["config", "uploadpack.allowFilter", "true"]);
    git_run(
        &bare,
        &["config", "uploadpack.allowReachableSHA1InWant", "true"],
    );
    clone_with_runner(
        &format!("file://{}", bare.display()),
        &target,
        Some(revision.trim()),
        "wordpress",
        |cwd, args| {
            assert!(!args.contains(&"--branch"));
            let result = git::run_git(cwd, args, "test SHA fetch");
            assert!(result.is_ok(), "sparse stage failed: {args:?}: {result:?}");
            result
        },
    )
    .unwrap();
    assert!(!target.join("crates").exists());
    assert!(!target.join("extensions/other").exists());
    assert_eq!(
        git_run(&target, &["rev-parse", "--is-shallow-repository"]).trim(),
        "true"
    );
    assert_eq!(git_run(&target, &["rev-parse", "HEAD"]), revision);
    assert!(target.join("extensions/wordpress/wordpress.json").is_file());
    assert!(target.join("extensions/shared/helper.sh").is_file());
}

#[test]
fn sparse_setup_failure_retries_full_blobless_clone() {
    let repo = fixture();
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("clone");
    let mut failed = false;
    clone_with_runner(
        &format!("file://{}", repo.path().display()),
        &target,
        None,
        "wordpress",
        |cwd, args| {
            if args.first() == Some(&"sparse-checkout") {
                failed = true;
                return Err(Error::internal_io(
                    "simulated unsupported sparse checkout",
                    None,
                ));
            }
            git::run_git(cwd, args, "test fallback")
        },
    )
    .unwrap();
    assert!(failed);
    assert!(target.join("crates/unrelated/src/large").is_file());
    assert!(target.join("extensions/shared/helper.sh").is_file());
    assert_eq!(
        git_run(&target, &["config", "remote.origin.partialclonefilter"]).trim(),
        "blob:none"
    );
}

#[test]
fn only_batched_pins_tolerate_missing_sparse_layouts() {
    let repo = fixture();
    let source = format!("file://{}", repo.path().display());
    let commit = git::head_sha(repo.path()).unwrap();
    git_run(
        repo.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "new tip"],
    );
    let scratch = tempfile::tempdir().unwrap();

    let install = scratch.path().join("install");
    clone_with_history(
        &source,
        &install,
        Some(&commit),
        &["wordpress", "missing"],
        &[],
    )
    .unwrap();
    assert!(install.join("crates/unrelated/src/large").is_file());

    let pin = scratch.path().join("single-pin");
    checkout_pinned_extensions(&source, &pin, &commit, &["missing"], &|| Ok(())).unwrap();
    assert!(pin.join("crates/unrelated/src/large").is_file());
    assert_eq!(git::head_sha(&pin).as_deref(), Some(commit.as_str()));

    let batch = scratch.path().join("batch");
    checkout_pinned_extensions(&source, &batch, &commit, &["wordpress", "missing"], &|| {
        Ok(())
    })
    .unwrap();
    assert!(batch.join("extensions/wordpress/wordpress.json").is_file());
    assert!(!batch.join("crates").exists());
    assert!(!batch.join("extensions/missing").exists());
}

#[test]
fn sparse_clone_uses_requested_branch_or_tag_tree() {
    let repo = fixture();
    git_run(repo.path(), &["checkout", "-b", "release"]);
    std::fs::write(repo.path().join("extensions/wordpress/release"), "release").unwrap();
    git_run(repo.path(), &["add", "."]);
    git_run(repo.path(), &["commit", "-m", "release"]);
    git_run(repo.path(), &["checkout", "-"]);
    git_run(repo.path(), &["tag", "v1", "release"]);
    for revision in ["release", "v1"] {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("clone");
        clone_extension(
            &format!("file://{}", repo.path().display()),
            &target,
            Some(revision),
            "wordpress",
        )
        .unwrap();
        assert!(target.join("extensions/wordpress/release").is_file());
        assert!(target.join("extensions/shared/helper.sh").is_file());
        assert!(!target.join("crates").exists());
        assert_eq!(
            git_run(&target, &["rev-parse", "--is-shallow-repository"]).trim(),
            "true"
        );
    }
}
