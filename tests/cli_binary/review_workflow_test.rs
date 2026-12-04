use serde_json::Value;
use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("run fixture git command");
    assert!(output.status.success(), "{args:?}: {output:?}");
}

fn review_test(root: &Path, extra: &[&str]) -> (Value, i32) {
    let home = tempfile::tempdir().expect("temporary Homeboy config");
    let output = Command::new(env!("CARGO_BIN_EXE_homeboy"))
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH"))
        .env("HOME", home.path())
        .env("HOMEBOY_NO_UPDATE_CHECK", "1")
        .args([
            "--placement",
            "local",
            "review",
            "test",
            "fixture",
            "--path",
            ".",
        ])
        .args(extra)
        .output()
        .expect("run review test");
    let data: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!("{err}: {output:?}");
    });
    assert!(data["data"].is_object(), "{data}");
    (
        data["data"].clone(),
        output.status.code().expect("exit code"),
    )
}

#[test]
fn review_test_selects_pr_workflows_for_changed_package_without_homeboy_config() {
    let repo = tempfile::tempdir().expect("fixture repo");
    let root = repo.path();
    git(root, &["init", "-b", "main"]);
    std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
    for package in ["one", "two"] {
        std::fs::create_dir_all(root.join(format!("packages/{package}"))).unwrap();
        std::fs::write(root.join(format!("packages/{package}/source")), "base").unwrap();
        std::fs::write(
            root.join(format!(".github/workflows/{package}.yml")),
            format!(
                r#"
on:
  pull_request:
    paths: ['packages/{package}/**']
jobs:
  check:
    runs-on: ubuntu-latest
    defaults:
      run:
        working-directory: packages/{package}
    steps:
      - uses: actions/checkout@v6
      - uses: vendor/unsupported@v1
      - run: printf '%s' installed > ran
      - run: test "$(cat ran)" = installed
  matrix:
    strategy:
      matrix:
        version: [1, 2]
    steps:
      - run: echo '${{{{ matrix.version }}}}'
"#
            ),
        )
        .unwrap();
    }
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "base",
        ],
    );
    git(root, &["switch", "-c", "feature"]);
    std::fs::write(root.join("packages/one/source"), "changed").unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "change package one",
        ],
    );

    let (preview, code) = review_test(root, &["--preview", "--changed-since", "main"]);
    assert_eq!(code, 0);
    let commands = preview["plan"]["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2, "{preview}");
    assert_eq!(
        commands[0]["source"]["workflow"],
        ".github/workflows/one.yml"
    );
    assert_eq!(commands[0]["source"]["job"], "check");
    assert_eq!(commands[0]["working_directory"], "packages/one");
    assert_eq!(commands[0]["run"], "printf '%s' installed > ran");
    let skipped = preview["plan"]["skipped"].as_array().unwrap();
    assert!(skipped.iter().any(|skip| skip["reason"]
        .as_str()
        .unwrap()
        .contains("vendor/unsupported")));
    assert!(skipped
        .iter()
        .any(|skip| skip["reason"].as_str().unwrap().contains("strategy")));
    assert!(skipped.iter().any(
        |skip| skip["source"]["workflow"] == ".github/workflows/two.yml"
            && skip["reason"].as_str().unwrap().contains("path filters")
    ));
    assert!(
        !root.join("packages/one/ran").exists(),
        "preview must not execute steps"
    );

    let (run, code) = review_test(root, &["--changed-since", "main"]);
    assert_eq!(code, 0, "{run}");
    assert_eq!(run["results"][1]["status"], "passed");
    assert!(root.join("packages/one/ran").exists());
    assert!(!root.join("packages/two/ran").exists());
}

#[test]
fn review_test_projects_homeboy_action_args_onto_configured_test() {
    let repo = tempfile::tempdir().expect("fixture repo");
    let root = repo.path();
    git(root, &["init", "-b", "main"]);
    std::fs::write(
        root.join("homeboy.json"),
        r#"{"id":"fixture","scripts":{"test":["printf ran > ran"]}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
    std::fs::write(
        root.join(".github/workflows/ci.yml"),
        r#"
on: [push, pull_request]
jobs:
  reusable:
    uses: Extra-Chill/homeboy-action/.github/workflows/ci.yml@v2
    with:
      commands: review lint,review test --skip-lint
      args: --setting-json 'example="two words"'
      scope: auto
  composite:
    steps:
      - uses: Extra-Chill/homeboy-action@v2
        with:
          commands: test
          scope: full
"#,
    )
    .unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "base",
        ],
    );
    let (preview, code) = review_test(root, &["--preview", "--changed-since", "main"]);
    assert_eq!(code, 0);
    let commands = preview["plan"]["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2, "{preview}");
    assert_eq!(commands[0]["source"]["job"], "reusable");
    assert_eq!(
        commands[0]["argv"],
        serde_json::json!([
            "review",
            "test",
            "fixture",
            "--path",
            ".",
            "--skip-lint",
            "--changed-since",
            "main",
            "--setting-json",
            "example=\"two words\""
        ])
    );
    assert_eq!(commands[1]["source"]["job"], "composite");
    assert_eq!(
        commands[1]["argv"],
        serde_json::json!(["review", "test", "fixture", "--path", "."])
    );
    assert!(!root.join("ran").exists());

    // Run just the full-scope composite invocation against the component script.
    std::fs::write(
        root.join(".github/workflows/ci.yml"),
        "on: pull_request\njobs:\n  composite:\n    steps:\n      - uses: Extra-Chill/homeboy-action@v2\n        with:\n          commands: test\n          scope: full\n",
    )
    .unwrap();
    let (run, code) = review_test(root, &[]);
    assert_eq!(code, 0, "{run}");
    assert_eq!(run["results"][0]["status"], "passed");
    assert_eq!(std::fs::read_to_string(root.join("ran")).unwrap(), "ran");
}
