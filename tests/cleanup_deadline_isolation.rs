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

    fixture.release_descendant();
    assert!(
        !fixture.survivor.exists(),
        "the timed-out category's descendant survived its process-group deadline"
    );
}

#[test]
fn bare_apply_protects_cargo_budget_from_slow_inventories() {
    let fixture = CleanupHangFixture::new();
    let root = fixture.root.path();
    let config = root.join("config");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("homeboy.json"),
        r#"{"retention":{"cleanup_aggregate_max_seconds":32}}"#,
    )
    .unwrap();

    let shared = root
        .join("shared")
        .join(format!("homeboy-{}", "a".repeat(64)));
    let caller = root.join("caller");
    let stale = std::time::SystemTime::now() - Duration::from_secs(400 * 86_400);
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("artifact"), b"shared payload").unwrap();
    std::fs::write(shared.join(".homeboy-last-used-ms"), "1").unwrap();
    std::fs::File::create(shared.join(".homeboy-lock")).unwrap();
    std::fs::create_dir_all(caller.join("debug/.fingerprint")).unwrap();
    std::fs::write(caller.join("debug/app"), b"caller payload").unwrap();
    std::fs::write(caller.join(".rustc_info.json"), "{}").unwrap();
    std::fs::write(
        caller.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    for path in [
        shared.clone(),
        shared.join("artifact"),
        shared.join(".homeboy-last-used-ms"),
        caller.clone(),
        caller.join("debug"),
        caller.join("debug/.fingerprint"),
        caller.join(".rustc_info.json"),
        caller.join("CACHEDIR.TAG"),
    ] {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(stale)
            .unwrap();
    }

    let output = fixture.run_with_timeout(&["--placement", "local", "cleanup", "--apply"], 14_000);
    assert_eq!(output["status"], "partial_failure", "{output:#}");
    let rows = output["data"]["categories"].as_array().unwrap();
    assert!(
        rows.iter().any(|row| row["outcome"] == "timed_out"),
        "{output:#}"
    );
    for name in ["shared_cargo_targets", "caller_cargo_targets"] {
        let row = rows.iter().find(|row| row["category"] == name).unwrap();
        // 11 s minimum wall allowance, less the 5 s supervisor reap allowance.
        assert!(row["timeout_ms"].as_u64().unwrap() >= 6_000, "{row:#}");
        assert_eq!(row["applied_count"], 1, "{row:#}");
    }
    assert!(!shared.exists());
    assert!(!caller.exists());
}

#[test]
fn excluded_worktree_categories_never_enter_their_internals() {
    let fixture = CleanupHangFixture::new();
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
    let output = fixture.run(&["cleanup", "retained-storage", "--limit", "7"]);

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

    fixture.release_descendant();
    assert!(!fixture.survivor.exists());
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

    fixture.release_descendant();
    assert!(!fixture.survivor.exists());
}

struct CleanupHangFixture {
    root: tempfile::TempDir,
    script: PathBuf,
    invoked: PathBuf,
    release: PathBuf,
    survivor: PathBuf,
}

impl CleanupHangFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("cleanup fixture");
        let script = root.path().join("cleanup-category-fixture.sh");
        let invoked = root.path().join("invoked");
        let release = root.path().join("release");
        let survivor = root.path().join("survivor");
        homeboy_test_support::write_executable(&script, format!(
                "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$1\" >> '{}'\ncase \"$1\" in\n  repo_artifacts|retained_storage|controller_scratch)\n    (while [ ! -f '{}' ]; do sleep 0.01; done; touch '{}') &\n    while :; do sleep 1; done\n    ;;\nesac\n",
                invoked.display(),
                release.display(),
                survivor.display(),
            ), 0o755)
        .expect("write cleanup fixture");

        Self {
            root,
            script,
            invoked,
            release,
            survivor,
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
            .env("HOMEBOY_CONFIG_ROOT", self.root.path().join("config"))
            .env("HOMEBOY_DATA_DIR", self.root.path().join("data"))
            .env("HOMEBOY_ARTIFACT_ROOT", self.root.path().join("artifacts"))
            .env("HOMEBOY_CARGO_TARGET_ROOT", self.root.path().join("shared"))
            .env(
                "HOMEBOY_RUNTIME_TMPDIR",
                self.root.path().join("runtime-tmp"),
            )
            .env("XDG_CACHE_HOME", self.root.path().join("cache"))
            .env("TMPDIR", self.root.path())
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

    fn release_descendant(&self) {
        std::fs::write(&self.release, "release").expect("release fixture descendant");
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn homeboy_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_homeboy").expect("CARGO_BIN_EXE_homeboy"))
}
