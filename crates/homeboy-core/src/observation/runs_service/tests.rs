//! Service-level coverage. The CLI adapter in `commands::runs` keeps the
//! full integration coverage (JSON shape, markdown, error messages); here
//! we exercise the standalone service surface so callers outside the CLI
//! can rely on it without re-deriving guarantees from the command tests.

use super::*;
use crate::observation::{NewRunRecord, TerminalRunAgePolicy};
use crate::test_support::with_isolated_home;
use serde_json::Value;
use std::sync::{mpsc, Mutex};

fn sample_run(kind: &str) -> NewRunRecord {
    crate::observation::NewRunRecordBuilder::new(kind)
        .component_id("homeboy")
        .command(format!("homeboy {kind}"))
        .cwd_path(std::path::Path::new("/tmp/homeboy-fixture"))
        .homeboy_version("test-version")
        .git_sha(Some("abc123".to_string()))
        .rig_id("studio")
        .metadata(Value::Null)
        .build()
}

#[test]
fn require_run_returns_validation_error_for_missing_run() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let err = require_run(&store, "missing-run").expect_err("missing");
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("run record not found"));
    });
}

#[test]
fn terminal_retention_is_dry_run_by_default_and_deletes_owned_lifecycle_on_apply() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let terminal = store
            .start_run(sample_run("agent-task"))
            .expect("terminal run");
        store
            .finish_run(&terminal.id, RunStatus::Pass, None)
            .expect("finish run");
        store
            .record_url_artifact(&terminal.id, "report", "https://example.test/report")
            .expect("artifact");
        let artifact_path = crate::artifacts::root()
            .expect("artifact root")
            .join(&terminal.id)
            .join("report.json");
        std::fs::create_dir_all(artifact_path.parent().expect("artifact parent"))
            .expect("artifact parent");
        std::fs::write(&artifact_path, "{}").expect("artifact bytes");
        let local_artifact = store
            .record_artifact(&terminal.id, "local_report", &artifact_path)
            .expect("local artifact");
        let recorded_artifact_path = {
            let path = std::path::PathBuf::from(&local_artifact.path);
            if path.is_absolute() {
                path
            } else {
                crate::artifacts::root().expect("artifact root").join(path)
            }
        };
        let lifecycle_dir = crate::paths::homeboy_data()
            .expect("homeboy data")
            .join("agent-task-runs")
            .join(&terminal.id);
        std::fs::create_dir_all(&lifecycle_dir).expect("lifecycle directory");
        std::fs::write(lifecycle_dir.join("plan.json"), "{}").expect("lifecycle evidence");
        let active = store.start_run(sample_run("trace")).expect("active run");
        let path = store.status().expect("status").path;
        drop(store);
        let db = rusqlite::Connection::open(path).expect("raw db");
        db.execute(
            "UPDATE runs SET finished_at = '2000-01-01T00:00:00Z' WHERE id = ?1",
            [&terminal.id],
        )
        .expect("age terminal run");

        let dry = retain_terminal_runs(
            TerminalRunRetentionOptions {
                apply: false,
                age_policy: TerminalRunAgePolicy::resolve(30, Some(1)),
                limit: 10,
                cursor: None,
                deadline: None,
            },
            |_| {},
        )
        .expect("dry run");
        assert_eq!(dry.candidate_run_ids, vec![terminal.id.clone()]);
        assert_eq!(dry.artifact_cleanup.inspected_count, 2);
        assert_eq!(dry.estimated_bytes, 4);
        assert_eq!(dry.reclaimed_bytes, 0);
        assert_eq!(dry.lifecycle_directories.len(), 1);
        assert!(dry.lifecycle_directories[0].exists);
        assert!(lifecycle_dir.exists());
        assert!(recorded_artifact_path.exists());

        let applied = retain_terminal_runs(
            TerminalRunRetentionOptions {
                apply: true,
                age_policy: TerminalRunAgePolicy::resolve(30, Some(1)),
                limit: 10,
                cursor: None,
                deadline: None,
            },
            |_| {},
        )
        .expect("apply");
        assert_eq!(applied.removed_run_count, 1);
        assert_eq!(applied.reclaimed_bytes, 4);
        let store = ObservationStore::open_initialized().expect("reopen");
        assert!(store
            .get_run(&terminal.id)
            .expect("terminal read")
            .is_none());
        assert!(store
            .list_artifacts(&terminal.id)
            .expect("artifact read")
            .is_empty());
        assert!(!lifecycle_dir.exists());
        assert!(!recorded_artifact_path.exists());
        assert!(store.get_run(&active.id).expect("active read").is_some());
    });
}

#[test]
fn terminal_retention_sweeps_released_executor_artifacts_and_candidate_bundles() {
    use crate::test_support::EnvVarGuard;
    use std::time::{Duration, SystemTime};

    with_isolated_home(|home| {
        let _xdg = EnvVarGuard::unset("XDG_DATA_HOME");
        let artifact_root = home.path().join("external-artifacts");
        let _artifacts = EnvVarGuard::set("HOMEBOY_ARTIFACT_ROOT", &artifact_root);
        let mut store = ObservationStore::open_initialized().expect("store");
        assert!(!artifact_root.starts_with(store.data_root().unwrap()));
        let old = SystemTime::now() - Duration::from_secs(60 * 86_400);
        let cases = [
            ("deleted-old", false, true, false),
            ("existing", true, true, true),
            ("deleted-recent", false, false, true),
            ("existing/alias", true, true, true),
        ];
        let roots = ["executor-artifacts", "candidate-bundles"]
            .map(|name| artifact_root.join("agent-task").join(name));
        for (id, has_row, stale, _) in cases {
            store
                .start_run_with_id(sample_run("agent-task"), id.to_string())
                .expect("start run");
            if !has_row {
                store
                    .finish_run(id, RunStatus::Pass, None)
                    .expect("finish run");
            }
            for root in &roots {
                let dir = root.join(crate::paths::sanitize_path_segment(id));
                fs::create_dir_all(&dir).expect("artifact directory");
                fs::write(dir.join("payload"), "artifact bytes").expect("artifact bytes");
                if stale {
                    fs::File::open(&dir).unwrap().set_modified(old).unwrap();
                }
            }
        }

        assert_eq!(
            store
                .delete_terminal_runs(&["deleted-old".into(), "deleted-recent".into()])
                .unwrap(),
            2
        );

        #[cfg(unix)]
        let outside = {
            let outside = home.path().join("not-owned-by-retention");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("keep"), "outside bytes").unwrap();
            for root in &roots {
                let orphan = root.join("deleted-old");
                std::os::unix::fs::symlink(&outside, orphan.join("link")).unwrap();
                fs::File::open(orphan).unwrap().set_modified(old).unwrap();
            }
            outside
        };

        let age_policy = TerminalRunAgePolicy::configured(30);
        let limit = 3;
        // Resume a cursor saved by the old walk at the end of its last root.
        let mut cursor = Some(
            serde_json::json!({
                "as_of_micros": chrono::Utc::now().timestamp_micros(),
                "age_policy": age_policy,
                "limit": limit,
                "after": null,
                "file_state": { "root": "cooks", "after": "last-cook" },
            })
            .to_string(),
        );
        let mut removed = 0;
        for _ in 0..3 {
            let applied = retain_terminal_runs(
                TerminalRunRetentionOptions {
                    apply: true,
                    age_policy,
                    limit,
                    cursor,
                    deadline: None,
                },
                |_| {},
            )
            .expect("apply");
            assert!(applied.file_state.inspected_count <= limit as usize);
            removed += applied.file_state.removed_directory_count;
            cursor = applied.next_cursor;
            if cursor.is_none() {
                break;
            }
        }

        for (id, _, _, kept) in cases {
            for root in &roots {
                let dir = root.join(crate::paths::sanitize_path_segment(id));
                assert_eq!(dir.exists(), kept, "{}", dir.display());
            }
        }
        assert_eq!(removed, 2);
        assert!(cursor.is_none());
        #[cfg(unix)]
        {
            assert!(outside.join("keep").is_file());
            let agent_task = artifact_root.join("agent-task");
            let linked_root = outside.join("agent-task");
            fs::rename(&agent_task, &linked_root).unwrap();
            std::os::unix::fs::symlink(&linked_root, &agent_task).unwrap();
            let dir = linked_root.join("executor-artifacts/deleted-old");
            fs::create_dir(&dir).unwrap();
            fs::File::open(&dir).unwrap().set_modified(old).unwrap();
            retain_terminal_runs(
                TerminalRunRetentionOptions {
                    apply: true,
                    age_policy,
                    limit,
                    cursor: None,
                    deadline: None,
                },
                |_| {},
            )
            .expect("skip symlinked ancestor");
            assert!(dir.is_dir());
        }
    });
}

/// Unix-only: blocking a candidate run requires an artifact path that exists
/// but fails the safety revalidation, and a symlink is the portable-enough way
/// to produce that state.
#[cfg(unix)]
#[test]
fn terminal_retention_counts_only_the_runs_it_actually_deleted() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");

        // Two aged terminal runs. One holds an artifact that cleanup must
        // refuse (a symlink), so retention plans it as blocked and deletes
        // only the other one.
        let removable = store.start_run(sample_run("test")).expect("removable run");
        let blocked = store.start_run(sample_run("test")).expect("blocked run");
        for run in [&removable, &blocked] {
            store
                .finish_run(&run.id, RunStatus::Pass, None)
                .expect("finish run");
        }

        let source = home.path().join("source.json");
        std::fs::write(&source, "{}").expect("source bytes");
        let removable_artifact = store
            .record_artifact(&removable.id, "report", &source)
            .expect("removable artifact");
        let blocked_artifact = store
            .record_artifact(&blocked.id, "report", &source)
            .expect("blocked artifact");

        // Replace the recorded bytes with a symlink so classification returns
        // `skip` with `exists = true`, which is what blocks a candidate run.
        let blocked_path = std::path::PathBuf::from(&blocked_artifact.path);
        std::fs::remove_file(&blocked_path).expect("drop blocked bytes");
        std::os::unix::fs::symlink(&source, &blocked_path).expect("symlink blocked bytes");

        let path = store.status().expect("status").path;
        drop(store);
        let db = rusqlite::Connection::open(path).expect("raw db");
        for id in [&removable.id, &blocked.id] {
            db.execute(
                "UPDATE runs SET finished_at = '2000-01-01T00:00:00Z' WHERE id = ?1",
                [id],
            )
            .expect("age terminal run");
        }
        drop(db);

        let applied = retain_terminal_runs(
            TerminalRunRetentionOptions {
                apply: true,
                age_policy: TerminalRunAgePolicy::resolve(30, Some(1)),
                limit: 10,
                cursor: None,
                deadline: None,
            },
            |_| {},
        )
        .expect("apply");

        assert_eq!(applied.candidate_run_ids.len(), 2);
        assert_eq!(applied.skipped_run_ids, vec![blocked.id.clone()]);
        // Before the accounting fix this reported `1 - 1 == 0` because the
        // planning-loop skip was subtracted from a set it was never in.
        assert_eq!(applied.removed_run_count, 1);

        let store = ObservationStore::open_initialized().expect("reopen");
        assert!(store
            .get_run(&removable.id)
            .expect("removable read")
            .is_none());
        assert!(store.get_run(&blocked.id).expect("blocked read").is_some());
        assert!(!std::path::Path::new(&removable_artifact.path).exists());
        assert!(std::fs::symlink_metadata(&blocked_path).is_ok());
    });
}

/// A run that ended settles the worktree record that still names it (#20267),
/// so the run ages out. The checkout itself is never touched.
#[test]
fn terminal_retention_settles_the_worktree_records_of_ended_runs() {
    use crate::worktree::{CleanupPolicy, TaskWorktreeState};
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let db = rusqlite::Connection::open(store.status().expect("status").path).expect("raw db");
        // Run state, its stored status, and the disposition it settles.
        let states = [
            ("succeeded", Some("pass"), Some("succeeded")),
            ("failed", Some("fail"), Some("failed")),
            ("cancelled", Some("skipped"), Some("cancelled")),
            ("live", Some("running"), None),
            ("missing", None, None),
        ];
        let mut cases = Vec::new();
        for (state, status, disposition) in states {
            for present in [true, false] {
                let id = format!("{state}-{}", if present { "present" } else { "gone" });
                let checkout = home.path().join("checkouts").join(&id);
                if present {
                    fs::create_dir_all(&checkout).expect("checkout");
                    fs::write(checkout.join("uncommitted.txt"), "work").expect("work");
                }
                if let Some(status) = status {
                    db.execute(
                        "INSERT INTO runs(id, kind, started_at, finished_at, status) VALUES (?1, 'agent-task', '2000-01-01', CASE ?2 WHEN 'running' THEN NULL ELSE '2000-01-01' END, ?2)",
                        [id.as_str(), status],
                    )
                    .expect("seed run");
                }
                crate::worktree::record_active_for_run_at_for_test(&id, &checkout, &id);
                cases.push((id, checkout, present, status, disposition));
            }
        }

        let applied = retain_terminal_runs(
            TerminalRunRetentionOptions {
                apply: true,
                age_policy: TerminalRunAgePolicy::configured(30),
                limit: 100,
                cursor: None,
                deadline: None,
            },
            |_| {},
        )
        .expect("apply");

        assert_eq!(applied.skipped_run_ids, Vec::<String>::new());
        for (id, checkout, present, status, disposition) in cases {
            let record = crate::worktree::read_record_for_test(&id);
            assert_eq!(record.terminal_disposition.as_deref(), disposition, "{id}");
            assert_eq!(
                record.state,
                if disposition.is_some() {
                    TaskWorktreeState::Terminal
                } else {
                    TaskWorktreeState::Active
                },
                "{id}"
            );
            assert_eq!(
                record.cleanup_policy == CleanupPolicy::PreserveOnFailure,
                matches!(disposition, Some("failed" | "cancelled")),
                "{id}"
            );
            assert_eq!(checkout.join("uncommitted.txt").exists(), present, "{id}");
            assert_eq!(
                store.get_run(&id).expect("run lookup").is_some(),
                status.is_some() && disposition.is_none(),
                "{id}"
            );
        }
    });
}

/// Seed one row in every run-owned child table for `run_id`.
fn seed_run_children(tx: &rusqlite::Transaction<'_>, run_id: &str) {
    let digest = format!("{:0>64}", run_id.len());
    let rows = [
        "INSERT INTO artifacts(id, run_id, kind, path, created_at, artifact_type, url) VALUES (?1 || ':artifact', ?1, 'report', 'https://example.test/r', '2000-01-01T00:00:00Z', 'url', 'https://example.test/r')",
        "INSERT INTO control_plane_action_claims(run_id, idempotency_digest, request_digest, state, owner_pid, accepted_at, outbox_state, terminal_json) VALUES (?1, ?2, ?2, 'completed', 1, '2000-01-01T00:00:00Z', 'terminal', '{}')",
        "INSERT INTO control_plane_event_appends(run_id, idempotency_digest, request_digest, event_id, sequence, created_at, event_json, durable) VALUES (?1, ?2, ?2, ?1 || ':event', 1, '2000-01-01T00:00:00Z', '{}', 1)",
        "INSERT INTO control_plane_work_intents(id, run_id, kind, version, payload_json, created_at) VALUES (?1 || ':intent', ?1, 'test', 1, '{}', '2000-01-01T00:00:00Z')",
        "INSERT INTO findings(id, run_id, tool, message, created_at) VALUES (?1 || ':finding', ?1, 'lint', 'm', '2000-01-01T00:00:00Z')",
        "INSERT INTO trace_spans(id, run_id, span_id, status) VALUES (?1 || ':span', ?1, 'span', 'pass')",
        "INSERT INTO trace_runs(run_id, component_id, scenario_id, status) VALUES (?1, 'homeboy', 'scenario', 'pass')",
    ];
    assert_eq!(
        rows.len(),
        crate::observation::store::RUN_OWNED_CHILD_TABLES.len()
    );
    for sql in rows {
        let uses_digest = sql.contains("?2");
        if uses_digest {
            tx.execute(sql, rusqlite::params![run_id, digest])
        } else {
            tx.execute(sql, rusqlite::params![run_id])
        }
        .expect("seed child row");
    }
}

fn run_child_count(db: &rusqlite::Connection, run_ids: &[String]) -> i64 {
    let mut total = 0;
    for table in crate::observation::store::RUN_OWNED_CHILD_TABLES {
        let mut statement = db
            .prepare(&format!("SELECT COUNT(*) FROM {table} WHERE run_id = ?1"))
            .expect("prepare child count");
        for id in run_ids {
            total += statement
                .query_row([id], |row| row.get::<_, i64>(0))
                .expect("child count");
        }
    }
    total
}

#[test]
fn terminal_retention_batches_deletes_and_applies_age_floors() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let path = store.status().expect("status").path;
        drop(store);

        let now = Utc::now();
        let ago = |days: i64| (now - Duration::days(days)).to_rfc3339();
        // (kind, finished days ago, status, expected removed)
        let cohorts = [
            ("cli-invocation", 5, "pass", true),
            ("cleanup", 5, "fail", true),
            ("cleanup.artifacts", 3, "error", true),
            ("review", 10, "pass", true),
            ("review", 6, "pass", false),
            ("review", 10, "fail", false),
            ("review", 10, "skipped", false),
            ("agent-task", 10, "stale", false),
            ("review", 31, "fail", true),
            ("cli-invocation", 1, "pass", false),
        ];
        let mut db = rusqlite::Connection::open(&path).expect("raw db");
        let tx = db.transaction().expect("seed tx");
        let mut removed = Vec::new();
        let mut retained = Vec::new();
        for (cohort, (kind, days, status, expect_removed)) in cohorts.iter().enumerate() {
            let count = if *expect_removed { 700 } else { 50 };
            for index in 0..count {
                let id = format!("{kind}-{cohort}-{index}");
                tx.execute(
                    "INSERT INTO runs(id, kind, started_at, finished_at, status) VALUES (?1, ?2, ?3, ?3, ?4)",
                    rusqlite::params![id, kind, ago(*days), status],
                )
                .expect("seed run");
                seed_run_children(&tx, &id);
                if *expect_removed {
                    removed.push(id);
                } else {
                    retained.push(id);
                }
            }
        }
        // Running runs, even very old internal ones, are never touched.
        for index in 0..5 {
            let id = format!("running-{index}");
            tx.execute(
                "INSERT INTO runs(id, kind, started_at, status) VALUES (?1, 'cli-invocation', ?2, 'running')",
                rusqlite::params![id, ago(90)],
            )
            .expect("seed running run");
            seed_run_children(&tx, &id);
            retained.push(id);
        }
        tx.commit().expect("commit seed");
        assert_eq!(removed.len(), 3_500);

        // Persisted rows follow the owning run's finish time, not the age of
        // the artifact itself. Put a newly written artifact on each cohort.
        let store = ObservationStore::open_initialized().expect("reopen store");
        let root = store.artifact_root().expect("artifact root");
        let source = _home.path().join("report.txt");
        fs::write(&source, b"abc").expect("report bytes");
        let mut local = Vec::new();
        for (index, (kind, _, _, expect_removed)) in cohorts.iter().enumerate() {
            let id = format!("{kind}-{index}-0");
            let artifact = store
                .record_artifact(&id, "report", &source)
                .expect("artifact");
            let path = std::path::PathBuf::from(&artifact.path);
            local.push((index, artifact.id, root.join(path), *expect_removed));
        }
        for (policy, expected) in [
            (TerminalRunAgePolicy::configured(30), &[0, 1, 2, 3, 8][..]),
            (
                TerminalRunAgePolicy::configured(4),
                &[0, 1, 2, 3, 4, 5, 6, 7, 8][..],
            ),
            (TerminalRunAgePolicy::resolve(30, Some(20)), &[8][..]),
        ] {
            let dry = cleanup_persisted_artifacts_with_store(
                &store,
                &root,
                PersistedArtifactCleanupOptions {
                    apply: false,
                    age_policy: policy,
                    run_id: None,
                    kind: Some("report".into()),
                    artifact_type: Some("file".into()),
                    run_kind: None,
                    component_id: None,
                    limit: 100,
                },
            )
            .expect("persisted dry run");
            let planned: Vec<_> = local
                .iter()
                .filter_map(|(index, id, path, _)| {
                    assert!(path.exists());
                    dry.rows
                        .iter()
                        .any(|row| row.artifact_id == *id && row.action == "remove")
                        .then_some(*index)
                })
                .collect();
            assert_eq!(planned, expected);
            assert_eq!(dry.totals.planned_size_bytes, 3 * expected.len() as u64);
        }
        drop(store);

        let mut total_removed = 0;
        let mut cursor = None;
        loop {
            let pass = retain_terminal_runs(
                TerminalRunRetentionOptions {
                    apply: true,
                    age_policy: TerminalRunAgePolicy::configured(30),
                    limit: 1000,
                    cursor,
                    deadline: None,
                },
                |_| {},
            )
            .expect("apply retention");
            assert!(pass.skipped_run_ids.is_empty());
            assert_eq!(
                pass.removed_run_count,
                (removed.len() - total_removed).min(1000)
            );
            assert_eq!(
                pass.artifact_cleanup.inspected_count,
                pass.removed_run_count + pass.artifact_cleanup.planned_record_count
            );
            assert!(pass.artifact_cleanup.blockers.is_empty());
            assert_eq!(
                pass.reclaimed_bytes,
                pass.artifact_cleanup.planned_record_count as u64 * 3
            );
            total_removed += pass.removed_run_count;
            cursor = pass.next_cursor;
            assert_eq!(pass.continuation_command.is_some(), cursor.is_some());
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(total_removed, removed.len());
        let store = ObservationStore::open_initialized().expect("reopen store");
        for (_, id, path, removed) in &local {
            assert_eq!(path.exists(), !removed);
            assert_eq!(
                store.get_artifact(id).expect("read artifact").is_some(),
                !removed
            );
        }

        let remaining = |ids: &[String]| -> i64 {
            ids.iter()
                .map(|id| {
                    db.query_row("SELECT COUNT(*) FROM runs WHERE id = ?1", [id], |row| {
                        row.get::<_, i64>(0)
                    })
                    .expect("run count")
                })
                .sum()
        };
        assert_eq!(remaining(&removed), 0);
        assert_eq!(run_child_count(&db, &removed), 0);
        assert_eq!(remaining(&retained), retained.len() as i64);
        assert_eq!(
            run_child_count(&db, &retained),
            (retained.len() * crate::observation::store::RUN_OWNED_CHILD_TABLES.len()
                + local.iter().filter(|(_, _, _, removed)| !removed).count()) as i64
        );
    });
}

#[test]
fn terminal_retention_replays_an_interrupted_page_and_advances_past_a_blocker() {
    with_isolated_home(|_| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let path = store.status().expect("status").path;
        let db = rusqlite::Connection::open(&path).expect("raw db");
        for id in ["blocked", "removable"] {
            db.execute(
                "INSERT INTO runs(id, kind, started_at, finished_at, status) VALUES (?1, 'agent-task', '2000-01-01', '2000-01-01', 'fail')",
                [id],
            ).expect("seed terminal run");
        }
        crate::worktree::record_for_run_for_test(
            "fixture@blocked",
            "blocked",
            crate::worktree::TaskWorktreeState::Active,
        );
        crate::worktree::register_live_owner_for_test("fixture@blocked", "blocked");
        let options = TerminalRunRetentionOptions {
            apply: true,
            age_policy: TerminalRunAgePolicy::configured(30),
            limit: 1,
            cursor: None,
            deadline: None,
        };
        let first = retain_terminal_runs(options.clone(), |_| {}).expect("blocked page");
        assert_eq!(first.skipped_run_ids, ["blocked"]);
        assert_eq!(first.removed_run_count, 0);
        let next = first.next_cursor.expect("continuation past blocker");

        let directory = crate::paths::homeboy_data()
            .unwrap()
            .join("agent-task-runs/removable");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("plan.json"), "{}").unwrap();
        let mut saw_checkpoint = false;
        let mut saw_compaction = false;
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = retain_terminal_runs(
                TerminalRunRetentionOptions {
                    cursor: Some(next),
                    ..options.clone()
                },
                |event| {
                    if event["phase"] == "plan_terminal_artifacts" {
                        let path = event["checkpoint_path"].as_str().expect("checkpoint path");
                        saw_checkpoint = Path::new(path).is_file() && directory.exists();
                    }
                    if event["phase"] == "compact_terminal_records" {
                        // Status reads while the apply still owns its checkpoint lock.
                        let reader =
                            ObservationStore::open_readonly().expect("read-only status store");
                        saw_compaction = !directory.exists()
                            && reader.get_run("removable").expect("run lookup").is_some();
                        panic!("simulate interruption between path removal and record compaction");
                    }
                },
            );
        }));
        assert!(interrupted.is_err() && saw_checkpoint && saw_compaction);
        let resumed = retain_terminal_runs(
            TerminalRunRetentionOptions {
                cursor: Some("@latest".to_owned()),
                ..options
            },
            |_| {},
        )
        .expect("resume the interrupted page");
        assert_eq!(resumed.candidate_run_ids, ["removable"]);
        assert_eq!(resumed.removed_run_count, 1);
        assert_eq!(resumed.reclaimed_bytes, 0);
        assert!(resumed.next_cursor.is_none());
    });
}

#[test]
fn missing_run_guidance_prints_runner_routed_retrieval_commands() {
    let hints = missing_run_guidance_for_runner_ids("run-123", vec!["homeboy-lab".to_string()]);
    assert_eq!(
        hints,
        vec![
            "Resolve runner-owned artifacts non-destructively from the controller: `homeboy runs artifacts run-123 --runner homeboy-lab` (routes to the generation that retains the run without rotating the shared tunnel).",
            "Check runner `homeboy-lab` from the controller: `homeboy runs list --runner homeboy-lab --limit 100`.",
            "Inspect run `run-123` directly on runner `homeboy-lab`: `homeboy runner exec homeboy-lab -- homeboy runs show run-123`.",
            "List artifacts for run `run-123` directly on runner `homeboy-lab`: `homeboy runner exec homeboy-lab -- homeboy runs artifacts run-123`.",
            "If the admission daemon is stale, read retained evidence without a refresh: `homeboy runner exec homeboy-lab --read-only-artifact -- homeboy runs artifacts run-123`.",
            "Export run `run-123` directly on runner `homeboy-lab`: `homeboy runner exec homeboy-lab -- homeboy runs export --run run-123 --output <dir>`.",
        ]
    );
}

#[test]
fn load_run_with_artifacts_uses_the_resolved_canonical_run_id() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(
                crate::observation::NewRunRecordBuilder::new("bench")
                    .component_id("homeboy")
                    .metadata(serde_json::json!({"run_id": "durable-label"}))
                    .build(),
            )
            .expect("run");
        store
            .record_url_artifact(&run.id, "frontend_url", "https://example.test/")
            .expect("record URL artifact");

        let (resolved, artifacts) =
            load_run_with_artifacts(&store, "durable-label").expect("resolved run and artifacts");

        assert_eq!(resolved.id, run.id);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].run_id, run.id);
        assert_eq!(
            artifacts[0].public_url.as_deref(),
            Some("https://example.test/")
        );
    });
}

#[test]
fn resolve_artifact_for_run_unknown_id_lists_available_names() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store.start_run(sample_run("bench")).expect("run");
        let err = resolve_artifact_for_run(&store, &run.id, "missing-artifact")
            .expect_err("missing artifact");
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("artifact record not found"));
        // With no artifacts recorded, the error is explicit rather than
        // listing phantom names.
        assert!(err.message.contains("no recorded artifacts"));

        let source = home.path().join("bench-results.json");
        std::fs::write(&source, br#"{"ok":true}"#).expect("source");
        store
            .record_artifact(&run.id, "bench_results", &source)
            .expect("record");

        let err = resolve_artifact_for_run(&store, &run.id, "does-not-exist")
            .expect_err("unknown artifact");
        assert!(
            err.message.contains("available artifact names")
                && err.message.contains("bench_results"),
            "expected available names listing the recorded kind, got: {}",
            err.message
        );
    });
}

#[test]
fn copy_local_file_artifact_writes_bytes_and_reports_metadata() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store.start_run(sample_run("bench")).expect("run");
        let source = home.path().join("bench-results.json");
        std::fs::write(&source, br#"{"ok":true}"#).expect("source");
        let artifact = store
            .record_artifact(&run.id, "bench_results", &source)
            .expect("record");

        let dest = home.path().join("downloaded.json");
        let outcome = copy_local_file_artifact(artifact.clone(), Some(dest.clone())).expect("copy");
        assert_eq!(outcome.run_id, run.id);
        assert_eq!(outcome.artifact_id, artifact.id);
        assert_eq!(outcome.output_path, dest);
        assert_eq!(std::fs::read(&dest).expect("downloaded"), br#"{"ok":true}"#);
    });
}

#[test]
fn classify_artifact_storage_recognizes_local_remote_and_metadata_only() {
    let mut artifact = ArtifactRecord {
        id: "a1".into(),
        run_id: "r1".into(),
        kind: "bench".into(),
        artifact_type: "file".into(),
        path: "/tmp/local".into(),
        url: None,
        public_url: None,
        viewer_url: None,
        viewer_links: Vec::new(),
        sha256: None,
        size_bytes: None,
        mime: None,
        metadata_json: Value::Null,
        created_at: "2026-06-12T00:00:00Z".into(),
    };
    assert_eq!(
        classify_artifact_storage(&artifact),
        ArtifactStorage::LocalFile
    );
    artifact.artifact_type = "metadata-only".into();
    artifact.path = "metadata-only:trace.zip".into();
    assert_eq!(
        classify_artifact_storage(&artifact),
        ArtifactStorage::MetadataOnly
    );
    artifact.artifact_type = "remote_file".into();
    assert_eq!(
        classify_artifact_storage(&artifact),
        ArtifactStorage::Remote
    );
    artifact.artifact_type = "url".into();
    assert_eq!(classify_artifact_storage(&artifact), ArtifactStorage::Other);
}

fn labeled_run(id: &str, command: &str, metadata: Value) -> RunRecord {
    RunRecord {
        id: id.into(),
        kind: "bench.matrix".into(),
        component_id: Some("homeboy".into()),
        started_at: "2026-06-26T00:00:00Z".into(),
        status: "fail".into(),
        command: Some(command.into()),
        metadata_json: metadata,
        ..Default::default()
    }
}

#[test]
fn run_matches_label_resolves_label_from_command_id_and_metadata() {
    let cases = [
        ("persisted-id", "", serde_json::json!(null)),
        (
            "command-label",
            "--run-id command-label",
            serde_json::json!(null),
        ),
        (
            "command-equals-label",
            "--run-id=command-equals-label",
            serde_json::json!(null),
        ),
        (
            "requested",
            "",
            serde_json::json!({ "requested_run_id": "requested" }),
        ),
        (
            "lab-label",
            "",
            serde_json::json!({ "lab": { "run_label": "lab-label" } }),
        ),
        (
            "lab-explicit",
            "",
            serde_json::json!({ "lab": { "explicit_run_id": "lab-explicit" } }),
        ),
        (
            "lab-requested",
            "",
            serde_json::json!({ "lab": { "requested_run_id": "lab-requested" } }),
        ),
        (
            "lab-mirror",
            "",
            serde_json::json!({ "lab": { "mirror_run_id": "lab-mirror" } }),
        ),
        (
            "proof",
            "",
            serde_json::json!({ "proof": { "provenance": { "run_id": "proof" } } }),
        ),
        (
            "caller",
            "",
            serde_json::json!({ "caller_run_id": "caller" }),
        ),
        (
            "mirror",
            "",
            serde_json::json!({ "mirror_run_id": "mirror" }),
        ),
        (
            "persisted",
            "",
            serde_json::json!({ "persisted_run_id": "persisted" }),
        ),
        ("run", "", serde_json::json!({ "run_id": "run" })),
    ];
    let runs = cases
        .iter()
        .enumerate()
        .map(|(index, (label, command, metadata))| {
            let id = if index == 0 {
                (*label).to_string()
            } else {
                format!("uuid-{index}")
            };
            labeled_run(&id, command, metadata.clone())
        })
        .collect::<Vec<_>>();

    for (index, (label, _, _)) in cases.iter().enumerate() {
        assert_eq!(
            runs.iter()
                .position(|run| run_lookup::run_matches_label(run, label)),
            Some(index),
            "label source `{label}` should resolve"
        );
    }

    // An unknown label matches nothing.
    assert!(!runs
        .iter()
        .any(|run| run_lookup::run_matches_label(run, "nope")));
}

#[test]
fn require_run_reads_terminal_lab_review_alias_while_runner_probe_is_stalled() {
    struct StalledProvider {
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl RunnerEvidenceProvider for StalledProvider {
        fn mirror_connected_runner_run(&self, _run_id: &str) -> Result<Option<RunRecord>> {
            self.entered.send(()).expect("signal stalled probe");
            self.release
                .lock()
                .expect("release lock")
                .recv()
                .expect("release stalled probe");
            Ok(None)
        }

        fn statuses(&self) -> Vec<RunnerConnectionInfo> {
            Vec::new()
        }

        fn daemon_api_get(&self, _runner_id: &str, _path: &str) -> Result<Value> {
            unreachable!("local lookup must not query the daemon")
        }

        fn refresh_run(
            &self,
            _: &ObservationStore,
            _: &RunRecord,
        ) -> Result<super::runner_evidence::MirroredRunRefresh> {
            unreachable!("local lookup must not reconcile runner evidence")
        }

        fn download_remote_artifact(
            &self,
            _path: &str,
            _output: Option<std::path::PathBuf>,
        ) -> Result<RemoteArtifactDownloadInfo> {
            unreachable!("local lookup must not hydrate artifacts")
        }
    }

    let _provider_lock = runner_evidence::runner_evidence_test_lock()
        .lock()
        .expect("provider test lock");

    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let label = "runner-exec-review-homeboy-lab-terminal-job";
        let run = RunRecord {
            id: "terminal-lab-review-mirror".to_string(),
            kind: "runner-exec".to_string(),
            started_at: "2026-07-28T00:00:00Z".to_string(),
            finished_at: Some("2026-07-28T00:01:00Z".to_string()),
            status: RunStatus::Fail.as_str().to_string(),
            metadata_json: serde_json::json!({
                "requested_run_id": label,
                "lab": {
                    "runner": { "id": "homeboy-lab" },
                    "remote_job": { "id": "terminal-job" }
                }
            }),
            ..Default::default()
        };
        store
            .import_run(&run)
            .expect("persist terminal Lab review run");
        let artifact_path = _home.path().join("terminal-evidence.json");
        std::fs::write(&artifact_path, br#"{"ok":true}"#).expect("artifact bytes");
        store
            .record_artifact(&run.id, "terminal_evidence", &artifact_path)
            .expect("persist terminal evidence");

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        runner_evidence::register_runner_evidence_provider(Box::new(StalledProvider {
            entered: entered_tx,
            release: Mutex::new(release_rx),
        }));
        let stalled = std::thread::spawn(|| {
            runner_evidence::with_runner_evidence(|provider| {
                provider.mirror_connected_runner_run("unrelated-run")
            })
        });
        entered_rx.recv().expect("secondary probe is stalled");

        let resolved = require_run(&store, label).expect("durable local terminal record");
        assert_eq!(resolved.id, run.id);
        assert_eq!(resolved.status, RunStatus::Fail.as_str());
        let artifacts = list_artifacts_for_run(&store, &run.id)
            .expect("durable artifact reader must not wait for the runner");
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].kind, "terminal_evidence");
        assert!(
            !stalled.is_finished(),
            "lookup completed before probe release"
        );

        release_tx.send(()).expect("release secondary probe");
        stalled
            .join()
            .expect("secondary probe joined")
            .expect("secondary probe result");
        runner_evidence::clear_runner_evidence_provider();
    });
}

#[test]
fn require_run_rejects_ambiguous_requested_run_id_alias() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let first = store
            .start_run(
                crate::observation::NewRunRecordBuilder::new("bench")
                    .component_id("homeboy")
                    .cwd_path(std::path::Path::new("/tmp/homeboy-fixture-a"))
                    .rig_id("studio-a")
                    .metadata(serde_json::json!({ "requested_run_id": "shared-label" }))
                    .build(),
            )
            .expect("first run");
        let second = store
            .start_run(
                crate::observation::NewRunRecordBuilder::new("bench")
                    .component_id("homeboy")
                    .cwd_path(std::path::Path::new("/tmp/homeboy-fixture-b"))
                    .rig_id("studio-b")
                    .metadata(serde_json::json!({ "requested_run_id": "shared-label" }))
                    .build(),
            )
            .expect("second run");

        let err = require_run(&store, "shared-label").expect_err("ambiguous label");
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err
            .message
            .contains("run label `shared-label` is ambiguous"));
        let joined = err
            .details
            .get("tried")
            .and_then(Value::as_array)
            .expect("disambiguation entries")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains(&first.id));
        assert!(joined.contains(&second.id));
        assert!(joined.contains("started_at="));
        assert!(joined.contains("component=homeboy"));
        assert!(joined.contains("rig=studio-a"));
        assert!(joined.contains("rig=studio-b"));
    });
}

fn lab_labeled_run(id: &str, kind: &str, label: &str, job_id: &str) -> RunRecord {
    RunRecord {
        id: id.to_string(),
        kind: kind.to_string(),
        component_id: Some("homeboy".to_string()),
        started_at: "2026-07-18T00:00:00Z".to_string(),
        status: "running".to_string(),
        command: Some(format!("homeboy {kind} --run-id {label}")),
        cwd: Some("/tmp/homeboy-fixture".to_string()),
        rig_id: Some("studio".to_string()),
        metadata_json: serde_json::json!({
            "requested_run_id": label,
            "lab": {
                "runner": { "id": "homeboy-lab" },
                "remote_job": { "id": job_id }
            }
        }),
        ..Default::default()
    }
}

#[test]
fn require_run_resolves_lab_label_to_caller_across_mirrors() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let caller = lab_labeled_run("caller", "fuzz", "shared-label", "job-1");
        store.upsert_imported_run(&caller).expect("caller");
        for id in ["mirror-a", "mirror-b", "mirror-c"] {
            store
                .upsert_imported_run(&lab_labeled_run(id, "runner-exec", "shared-label", "job-1"))
                .expect("mirror");
        }

        let resolved = require_run(&store, "shared-label").expect("canonical caller");
        assert_eq!(resolved.id, caller.id);
    });
}

#[test]
fn require_run_keeps_unrelated_lab_label_collision_ambiguous() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let caller = lab_labeled_run("caller", "fuzz", "shared-label", "job-1");
        let collision = lab_labeled_run("collision", "fuzz", "shared-label", "job-2");
        store.upsert_imported_run(&caller).expect("caller");
        for id in ["mirror-a", "mirror-b", "mirror-c"] {
            store
                .upsert_imported_run(&lab_labeled_run(id, "runner-exec", "shared-label", "job-1"))
                .expect("mirror");
        }
        store.upsert_imported_run(&collision).expect("collision");

        let err = require_run(&store, "shared-label").expect_err("ambiguous label");
        assert!(err.message.contains("2 persisted runs match"));
        let joined = err.details["tried"]
            .as_array()
            .expect("disambiguation entries")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains(&caller.id));
        assert!(joined.contains(&collision.id));
        assert!(!joined.contains("mirror-a"));
        assert!(!joined.contains("mirror-b"));
        assert!(!joined.contains("mirror-c"));
    });
}
