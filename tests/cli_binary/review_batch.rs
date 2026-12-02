use homeboy_test_support::git;
use serde_json::{json, Value};
use std::process::Command;

#[test]
fn review_batch_gates_the_combined_heads_and_verifies_which_pr_to_drop() {
    let repo = git::repo();
    let root = repo.path();
    let remote = tempfile::tempdir().unwrap();
    git::run(remote.path(), &["init", "--bare", "--initial-branch=main"]);
    git::run(
        root,
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    git::commit_file(
        root,
        "homeboy.json",
        &json!({"id": "batch-fixture", "default_verify_gates": [
            "git merge-base --is-ancestor __HOMEBOY_COOK_BASE_SHA__ HEAD && sh check.sh"
        ]})
        .to_string(),
        "declare the component gate",
    );
    git::commit_file(
        root,
        "check.sh",
        r#"#!/bin/sh
set -eu
printf '%s\n' "$(git log --first-parent --merges --format=%P)" >> "$HOME/batch-runs"
test ! -f producer || test ! -f consumer
"#,
        "check for a semantic conflict",
    );
    git::commit_file(root, "shared", "base\n", "shared file");
    let base = git::head(root);
    git::run(root, &["push", "origin", "HEAD:refs/heads/main"]);
    let publish = |pr, file, content| {
        git::run(root, &["switch", "--detach", &base]);
        git::commit_file(root, file, content, "change for PR");
        git::run(
            root,
            &["push", "origin", &format!("HEAD:refs/pull/{pr}/head")],
        );
        git::head(root)
    };
    let first = publish(18, "producer", "new format\n");
    let second = publish(7, "consumer", "expects old format\n");
    let third = publish(42, "unrelated", "separate change\n");
    let conflict_a = publish(50, "shared", "first edit\n");
    let _ = publish(51, "shared", "second edit\n");
    git::run(root, &["switch", "main"]);
    std::fs::write(root.join("shared"), "local edit\n").unwrap();
    let refs_before = git::output(root, &["show-ref"]);
    let home = tempfile::tempdir().unwrap();
    let runs = home.path().join("batch-runs");
    let batch = |prs, code| {
        let output = Command::new(std::env::var_os("CARGO_BIN_EXE_homeboy").unwrap())
            .current_dir(root)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("XDG_DATA_HOME", home.path().join(".local/share"))
            .env("XDG_STATE_HOME", home.path().join(".local/state"))
            .env("HOMEBOY_NO_UPDATE_CHECK", "1")
            .args(["--placement", "local", "review", "batch", "--prs", prs])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        let report = envelope["data"].clone();
        assert_eq!(report["schema"], "homeboy/review-batch/v1", "{envelope:#}");
        assert_eq!(report["base_sha"], base);
        report
    };

    let green = batch("7,42", 0);
    assert_eq!(green["status"], "passed");
    assert_eq!(green["probes"].as_array().unwrap().len(), 1);
    let parents = std::fs::read_to_string(&runs).unwrap();
    let merged_heads = parents
        .lines()
        .map(|line| line.split_whitespace().nth(1).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        merged_heads,
        [&third, &second],
        "first-parent log lists merges in reverse order"
    );
    std::fs::remove_file(&runs).unwrap();

    let failed = batch("18,7,42", 1);
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        failed["heads"],
        json!([{"pr":18,"sha":first}, {"pr":7,"sha":second}, {"pr":42,"sha":third}])
    );
    assert_eq!(failed["probes"][0]["prs"], json!([18, 7, 42]));
    assert_eq!(failed["probes"][0]["outcome"]["status"], "gate_failed");
    assert_eq!(failed["drop_pr"], 7);
    let proof = failed["probes"].as_array().unwrap().last().unwrap();
    assert_eq!(proof["prs"], json!([18, 42]));
    assert_eq!(proof["outcome"]["status"], "passed");

    let conflict = batch("50,51", 1);
    assert_eq!(conflict["heads"][0]["sha"], conflict_a);
    assert_eq!(
        conflict["probes"][0]["outcome"],
        json!({"status":"merge_conflict", "pr":51, "files":["shared"]})
    );
    assert_eq!(conflict["drop_pr"], 51);
    assert_eq!(git::head(root), base);
    assert_eq!(git::output(root, &["show-ref"]), refs_before);
    assert_eq!(
        std::fs::read_to_string(root.join("shared")).unwrap(),
        "local edit\n"
    );
}
