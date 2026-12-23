#![cfg(unix)]

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn hanging_category_returns_typed_partial_evidence_and_later_category_completes() {
    let fixture = CleanupHangFixture::new();
    let started = Instant::now();
    let output = fixture.run(&["cleanup", "--include", "repo-artifacts,release-artifacts"]);

    assert!(started.elapsed() < Duration::from_secs(15), "{output:#}");
    // The timed-out category found nothing to reclaim and nothing failed, so
    // this is truthful degraded coverage rather than a scheduled-run failure
    // (#14956). The incomplete coverage itself stays visible below in
    // `data.status`, `continuation_required`, and each category's own
    // `outcome`/`inventory_completeness`.
    assert_eq!(output["success"], true, "{output:#}");
    assert_eq!(output["data"]["status"], "partial", "{output:#}");
    assert_eq!(output["data"]["continuation_required"], true, "{output:#}");
    assert_eq!(output["data"]["candidate_count"], 0, "{output:#}");
    assert_eq!(output["data"]["failed_category_count"], 0, "{output:#}");
    let categories = output["data"]["categories"]
        .as_array()
        .expect("cleanup categories");
    assert_eq!(categories.len(), 2, "{output:#}");
    assert_eq!(categories[0]["category"], "repo_artifacts");
    assert_eq!(categories[0]["outcome"], "timed_out");
    assert_eq!(categories[0]["failure"]["code"], "cleanup.category_timeout");
    assert_eq!(categories[0]["inventory_completeness"], "partial");
    assert_eq!(
        categories[0]["continuation_command"],
        "homeboy cleanup --include repo-artifacts"
    );
    assert!(categories[0]["last_progress"]
        .as_str()
        .is_some_and(|progress| progress.contains("repo_artifacts")));
    assert_eq!(categories[1]["category"], "release_artifacts");
    assert_eq!(categories[1]["outcome"], "completed", "{output:#}");
    assert!(categories[1]["failure"].is_null(), "{output:#}");

    fixture.assert_descendant_was_killed();
}

#[test]
fn excluded_worktree_categories_never_enter_their_internals() {
    let fixture = CleanupHangFixture::new();
    // Nothing here depends on a hang, so let the included category return.
    std::fs::write(&fixture.no_hang, "").expect("disable fixture hang");
    let output = fixture.run(&[
        "cleanup",
        "--include",
        "repo-artifacts,task-worktrees",
        "--exclude",
        "task-worktrees",
    ]);

    assert_eq!(output["data"]["category_count"], 1, "{output:#}");
    let invoked = std::fs::read_to_string(&fixture.invoked).expect("fixture invocation log");
    assert_eq!(invoked.lines().collect::<Vec<_>>(), ["repo_artifacts"]);
    assert!(!invoked.contains("task_worktrees"));
}

#[test]
fn retained_storage_hang_returns_a_bounded_typed_continuation() {
    let fixture = CleanupHangFixture::new();
    let started = Instant::now();
    // Retained storage has no later category to leave time for, so its limit can
    // sit closer to the 5s the supervisor reserves for termination.
    let output = fixture.run_with_timeout(&["cleanup", "retained-storage", "--limit", "7"], 8_000);

    assert!(started.elapsed() < Duration::from_secs(15), "{output:#}");
    assert_eq!(output["success"], false, "{output:#}");
    assert_eq!(output["data"]["status"], "partial_failure", "{output:#}");
    assert_eq!(output["data"]["outcome"], "timed_out", "{output:#}");
    assert_eq!(
        output["data"]["failure"]["code"],
        "cleanup.category_timeout"
    );
    assert_eq!(
        output["data"]["continuation_command"],
        "homeboy cleanup retained-storage --limit 7"
    );
    assert!(output["data"]["last_progress"]
        .as_str()
        .is_some_and(|progress| progress.contains("retained_storage")));

    fixture.assert_descendant_was_killed();
}

#[test]
fn controller_scratch_timeout_in_primary_category_set_is_typed_and_resumable() {
    let fixture = CleanupHangFixture::new();
    let started = Instant::now();
    let output = fixture.run(&[
        "cleanup",
        "--include",
        "controller-scratch,runtime-tmp,terminal-runs",
        "--limit",
        "100",
    ]);

    assert!(started.elapsed() < Duration::from_secs(15), "{output:#}");
    let categories = output["data"]["categories"]
        .as_array()
        .expect("cleanup categories");
    let scratch = categories
        .iter()
        .find(|category| category["category"] == "controller_scratch")
        .expect("controller-scratch category");
    assert_eq!(scratch["outcome"], "timed_out", "{output:#}");
    assert_eq!(scratch["failure"]["code"], "cleanup.category_timeout");
    assert_eq!(scratch["inventory_completeness"], "partial");
    assert_eq!(
        scratch["continuation_command"],
        "homeboy cleanup --include controller-scratch --limit 100"
    );
    assert!(
        scratch["estimated_bytes"].as_u64().is_some(),
        "partial byte estimate is present"
    );
    assert!(categories
        .iter()
        .any(|category| category["category"] == "runtime_tmp"));
    assert!(categories
        .iter()
        .any(|category| category["category"] == "terminal_runs"));

    fixture.assert_descendant_was_killed();
}

struct CleanupHangFixture {
    root: tempfile::TempDir,
    script: PathBuf,
    invoked: PathBuf,
    no_hang: PathBuf,
    descendant_pid: PathBuf,
}

impl CleanupHangFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("cleanup fixture");
        let script = root.path().join("cleanup-category-fixture.sh");
        let invoked = root.path().join("invoked");
        let no_hang = root.path().join("no-hang");
        let descendant_pid = root.path().join("descendant-pid");
        homeboy_test_support::write_executable(&script, format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$1\" >> '{}'\n[ ! -e '{}' ] || exit 0\ncase \"$1\" in\n  repo_artifacts|retained_storage|controller_scratch)\n    sleep 600 &\n    echo $! > '{}'\n    while :; do sleep 1; done\n    ;;\nesac\n",
                invoked.display(),
                no_hang.display(),
                descendant_pid.display(),
            ), 0o755)
        .expect("write cleanup fixture");

        Self {
            root,
            script,
            invoked,
            no_hang,
            descendant_pid,
        }
    }

    fn run(&self, args: &[&str]) -> Value {
        self.run_with_timeout(args, 12_000)
    }

    fn run_with_timeout(&self, args: &[&str], timeout_ms: u64) -> Value {
        let output = Command::new(homeboy_bin())
            .args(args)
            .current_dir(self.root.path())
            .env("HOME", self.root.path())
            .env("HOMEBOY_NO_UPDATE_CHECK", "1")
            .env("HOMEBOY_TEST_CLEANUP_CATEGORY_FIXTURE", &self.script)
            .env(
                "HOMEBOY_TEST_CLEANUP_CATEGORY_TIMEOUT_MS",
                timeout_ms.to_string(),
            )
            .env_remove("HOMEBOY_INTERNAL_CLEANUP_CATEGORY_CHILD")
            .output()
            .expect("run cleanup fixture");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "cleanup output was not JSON ({error}); status={:?}; stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    /// The category's descendant started and did not outlive its deadline. It
    /// would otherwise run for ten minutes.
    fn assert_descendant_was_killed(&self) {
        let pid = std::fs::read_to_string(&self.descendant_pid).expect("descendant started");
        let deadline = Instant::now() + Duration::from_secs(10);
        // A killed orphan stays visible until its new parent reaps it.
        while process_exists(pid.trim()) {
            assert!(
                Instant::now() < deadline,
                "the timed-out category's descendant survived its process-group deadline"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn process_exists(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .output()
        .expect("check descendant process")
        .status
        .success()
}

fn homeboy_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_homeboy").expect("CARGO_BIN_EXE_homeboy"))
}
