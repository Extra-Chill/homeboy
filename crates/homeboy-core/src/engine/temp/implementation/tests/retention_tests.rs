use super::*;

#[test]
fn runtime_tmp_entry_removed_during_the_scan_does_not_fail_the_pass() {
    with_isolated_home(|_| {
        let root = owned_runtime_tmp_root();
        env::set_var(runtime_tmpdir_env(), root.path());

        // Managed entries are read newest first; unmanaged entries by name.
        let managed_gone = root.path().join("managed-2");
        let managed_kept = root.path().join("managed-1");
        fs::rename(failed_run("managed", 1), &managed_gone).expect("first managed entry");
        fs::rename(failed_run("managed", 1), &managed_kept).expect("second managed entry");
        let unmanaged_gone = root.path().join("unmanaged-a");
        let unmanaged_kept = root.path().join("unmanaged-b");
        fs::create_dir(&unmanaged_gone).expect("first unmanaged entry");
        fs::create_dir(&unmanaged_kept).expect("second unmanaged entry");

        let output = cleanup_runtime_tmp_root(
            root.path().to_path_buf(),
            RuntimeTempCleanupOptions {
                older_than_days: 0,
                ..bounded_options(true, None)
            },
            remove_runtime_tmp_tree,
            RootSweepScope::All,
            || {
                fs::remove_dir_all(&managed_gone).expect("concurrent managed deletion");
                fs::remove_dir_all(&unmanaged_gone).expect("concurrent unmanaged deletion");
            },
        )
        .expect("sweep continues after both disappearances");

        assert_eq!(output.planned_count, 2);
        assert_eq!(output.removed_count, 2);
        assert_eq!(output.rows.len(), 2);
        for path in [managed_kept, unmanaged_kept] {
            assert!(!path.exists());
            assert!(output
                .rows
                .iter()
                .any(|row| row.path == path.to_string_lossy() && row.action == "removed"));
        }
    });
}

#[test]
fn bounded_dry_run_plans_succeeded_dead_owner_before_measuring_retained_run() {
    with_isolated_home(|_| {
        let root = owned_runtime_tmp_root();
        env::set_var(runtime_tmpdir_env(), root.path());

        // Explicit timestamp suffixes put the failed run first in managed order.
        let succeeded = root.path().join("succeeded-1");
        let retained = root.path().join("retained-2");
        fs::rename(eligible_entry("homeboy-succeeded-dead", 0), &succeeded)
            .expect("name succeeded run");
        fs::rename(failed_run("homeboy-retained", 1), &retained).expect("name failed run");

        // One candidate fills the page. The failed run must not produce a
        // measured retention row until the sweep resumes, regardless of speed.
        let mut options = bounded_options(false, None);
        options.limit = 1;
        let first = cleanup_runtime_tmp_bounded(options).expect("first page");
        assert_eq!(first.planned_count, 1);
        assert_eq!(
            first.rows.len(),
            1,
            "retention measurement ran on the first page"
        );
        assert_eq!(first.rows[0].path, succeeded.to_string_lossy());
        assert_eq!(first.rows[0].action, "remove");

        options.cursor = Some(first.next_cursor.as_deref().expect("retention remains"));
        let resumed = cleanup_runtime_tmp_bounded(options).expect("resumed page");
        assert_eq!(resumed.rows.len(), 1);
        assert_eq!(resumed.rows[0].path, retained.to_string_lossy());
        assert_eq!(resumed.rows[0].action, "skip");
        assert!(
            resumed.rows[0].size_bytes > 0,
            "retained run was not measured"
        );
    });
}

#[test]
fn spent_runtime_tmp_passes_reclaim_both_backlogs() {
    for limit in [1, 8] {
        with_isolated_home(|_| {
            let root = owned_runtime_tmp_root();
            env::set_var(runtime_tmpdir_env(), root.path());
            let (live, _pin) = managed_run_temp_dir("live-runtime").expect("live run");
            let scratch = |purpose, ttl| {
                PathBuf::from(
                    scratch::allocate_scratch("retention-test", purpose, ttl)
                        .unwrap()
                        .path,
                )
            };
            let unexpired = scratch("live scratch", Duration::from_secs(3600));
            let late = scratch(
                "scratch that expires between sweeps",
                Duration::from_secs(3600),
            );
            let expired = scratch("expired scratch", Duration::ZERO);
            let mut owner = read_run_owner(&expired).unwrap();
            owner.scratch.as_mut().unwrap().expires_at = "2000-01-01T00:00:00Z".into();
            write_run_owner(&expired, &owner).unwrap();
            let stray = |name| {
                let path = root.path().join(name);
                fs::create_dir(&path).unwrap();
                path
            };
            let blocked = stray("stray-0");
            let blocked_file = blocked.join("payload");
            fs::write(&blocked_file, b"blocked").unwrap();
            fs::File::open(&blocked)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            let old_tree = stray("stray-a");
            let old_small = stray("stray-b");
            let nested = old_tree.join("vendor");
            fs::create_dir(&nested).unwrap();
            for index in 0..4 {
                fs::write(nested.join(format!("payload-{index}")), b"vendored").unwrap();
            }
            #[cfg(unix)]
            let _restore_mode = {
                use std::os::unix::fs::PermissionsExt;

                struct RestoreMode<'a>(&'a Path);
                impl Drop for RestoreMode<'_> {
                    fn drop(&mut self) {
                        let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
                    }
                }
                fs::set_permissions(&nested, fs::Permissions::from_mode(0o555)).unwrap();
                RestoreMode(&nested)
            };
            let cases = [
                (&live, 8, false, false),
                (&unexpired, 8, false, false),
                (&expired, 96, true, false),
                (&old_tree, 8, true, true),
                (&old_small, 1, true, true),
            ];
            for (path, files, _, unmanaged) in cases {
                for index in 0..files {
                    fs::write(path.join(format!("payload-{index}")), b"keep or reclaim").unwrap();
                }
                if unmanaged {
                    fs::File::open(path)
                        .unwrap()
                        .set_modified(SystemTime::UNIX_EPOCH)
                        .unwrap();
                }
            }

            let remaining = || {
                cases
                    .iter()
                    .filter(|(_, _, eligible, _)| *eligible)
                    .map(|(path, _, _, _)| {
                        fs::read_dir(path).map_or(0, |entries| 1 + entries.count())
                    })
                    .sum::<usize>()
                    + fs::read_dir(&nested).map_or(0, |entries| entries.count())
            };
            let mut cursor = None;
            let mut saw_failure = false;
            let mut saw_partial = false;
            let mut saw_unmanaged_progress_during_scratch = false;
            for _ in 0..160 {
                let mut options = bounded_options(true, None);
                options.limit = limit;
                options.deadline = Some(Instant::now());
                options.cursor = cursor.as_deref();
                let before = remaining();
                // Re-arm the one-shot seam so the first unmanaged entry can
                // fail on every pass, even when the test is run as root.
                BLOCKED_REMOVAL.with(|slot| slot.replace(Some(blocked_file.clone())));
                let output = cleanup_runtime_tmp_bounded(options);
                BLOCKED_REMOVAL.with(|slot| slot.take());
                let output = output.expect("bounded sweep");
                if before != 0 {
                    assert!(remaining() < before, "a spent applying pass stalled");
                }
                if expired.exists() {
                    assert!(expired.join(RUN_OWNER_FILE).is_file());
                    saw_unmanaged_progress_during_scratch |= !old_small.exists();
                }
                for row in &output.rows {
                    if row.path == blocked.to_string_lossy() {
                        assert_eq!(row.action, "failed");
                        saw_failure = true;
                    }
                    if row.path == expired.to_string_lossy() && row.action == "partial" {
                        saw_partial = true;
                    }
                    if [&live, &unexpired]
                        .iter()
                        .any(|path| row.path == path.to_string_lossy())
                    {
                        assert_eq!(row.action, "skip");
                        assert_eq!(row.size_bytes, 0);
                        assert_eq!(row.allocated_bytes, 0);
                    }
                }
                cursor = output.next_cursor;
                if !output.has_more {
                    break;
                }
                assert!(cursor.is_some(), "an unfinished sweep must be resumable");
            }
            assert!(saw_failure, "the sweep must encounter the blocked entry");
            assert!(
                cursor.is_none(),
                "a removal error must not strand the sweep"
            );
            assert!(blocked_file.is_file());
            assert!(!nested.exists(), "the read-only subtree was not reclaimed");
            assert!(
                saw_partial,
                "a spent pass must not remove the whole scratch tree"
            );
            assert!(
                saw_unmanaged_progress_during_scratch,
                "the scratch backlog starved unmanaged entries"
            );
            for (path, files, eligible, _) in cases {
                if eligible {
                    assert!(!path.exists(), "not reclaimed: {}", path.display());
                } else {
                    assert!(path.join(RUN_OWNER_FILE).is_file());
                    for index in 0..files {
                        assert!(path.join(format!("payload-{index}")).is_file());
                    }
                }
            }

            // Let a managed entry expire after its lane finished. A later
            // sweep must both reclaim it and retry the still-blocked entry.
            let mut owner = read_run_owner(&late).unwrap();
            owner.scratch.as_mut().unwrap().expires_at = "2000-01-01T00:00:00Z".into();
            write_run_owner(&late, &owner).unwrap();
            let mut retried_failure = false;
            for _ in 0..4 {
                let mut options = bounded_options(true, None);
                options.limit = limit;
                options.deadline = Some(Instant::now());
                options.cursor = cursor.as_deref();
                BLOCKED_REMOVAL.with(|slot| slot.replace(Some(blocked_file.clone())));
                let output = cleanup_runtime_tmp_bounded(options);
                BLOCKED_REMOVAL.with(|slot| slot.take());
                let output = output.expect("next bounded sweep");
                retried_failure |= output
                    .rows
                    .iter()
                    .any(|row| row.path == blocked.to_string_lossy() && row.action == "failed");
                cursor = output.next_cursor;
                if !output.has_more {
                    break;
                }
            }
            assert!(
                !late.exists(),
                "an unmanaged failure starved managed cleanup"
            );
            assert!(retried_failure, "a fresh sweep must retry removal failures");
            assert!(blocked_file.is_file());
            assert!(cursor.is_none());

            // Once the simulated failure is gone, that retry can succeed.
            let mut options = bounded_options(true, None);
            options.limit = limit;
            let output = cleanup_runtime_tmp_bounded(options).expect("fresh sweep");
            assert_eq!(output.removed_count, 1);
            assert!(!blocked.exists());
        });
    }
}

#[test]
fn active_invocation_lease_survives_transient_pin_loss() {
    with_isolated_home(|_| {
        let runtime_tmp = owned_runtime_tmp_root();
        env::set_var(runtime_tmpdir_env(), runtime_tmp.path());
        let run_dir = super::super::super::run_dir::RunDir::create().expect("run dir");
        let invocation = super::super::super::invocation::InvocationGuard::acquire(
            &run_dir,
            &super::super::super::invocation::InvocationRequirements::default(),
        )
        .expect("invocation");
        let exported_path = invocation.context().tmp_dir;
        #[cfg(unix)]
        let path = fs::read_link(&exported_path).expect("managed invocation temp target");
        #[cfg(not(unix))]
        let path = exported_path.clone();
        fs::remove_file(path.join(RUNTIME_TEMP_PIN_FILE)).expect("simulate pin loss");
        // The directory is named for the invocation short id now, so this filter
        // is resolved through the prefix recorded in `owner.json` (#14384).
        let mut options = bounded_options(false, Some("homeboy-invocation-tmp"));
        options.older_than_days = 0;

        let protected = cleanup_runtime_tmp_bounded(options).expect("protected dry run");
        assert_eq!(protected.removed_count, 0);
        let protected_row = protected
            .rows
            .iter()
            .find(|row| row.path == path.display().to_string())
            .expect("managed invocation temp row");
        assert_eq!(protected_row.action, "skip");
        assert!(protected_row.reason.contains("invocation lease"));
        assert!(path.exists());

        options.apply = true;
        let applied = cleanup_runtime_tmp_bounded(options).expect("protected apply");
        assert_eq!(applied.removed_count, 0);
        assert!(applied.rows.iter().any(|row| {
            row.path == path.display().to_string() && row.reason.contains("invocation lease")
        }));
        assert!(path.exists());

        drop(invocation);
        run_dir.cleanup();
    });
}

#[test]
fn an_interrupted_temp_removal_keeps_its_owner_record() {
    with_isolated_home(|_| {
        let runtime_tmp = owned_runtime_tmp_root();
        env::set_var(runtime_tmpdir_env(), runtime_tmp.path());
        let run_dir = crate::engine::run_dir::RunDir::create().expect("run dir");
        let invocation =
            crate::engine::invocation::InvocationGuard::acquire(&run_dir, &Default::default())
                .expect("invocation");
        let exported = invocation.context().tmp_dir;
        #[cfg(unix)]
        let path = fs::read_link(&exported).expect("managed invocation temp target");
        #[cfg(not(unix))]
        let path = exported;
        for name in ["payload-a", "payload-b"] {
            fs::write(path.join(name), b"payload").expect("temp payload");
        }
        // Fail the first payload visited, regardless of directory entry order.
        let payloads: Vec<_> = fs::read_dir(&path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|child| {
                child
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("payload-")
            })
            .collect();
        let [blocked, sibling] = payloads.as_slice() else {
            panic!("expected two payloads");
        };

        BLOCKED_REMOVAL.with(|slot| slot.replace(Some(blocked.clone())));
        drop(invocation);
        assert!(
            BLOCKED_REMOVAL.with(|slot| slot.take()).is_none(),
            "teardown attempted to remove the payload"
        );

        assert!(blocked.exists());
        assert!(
            !sibling.exists(),
            "a failed child must not strand its siblings"
        );
        let owner = read_run_owner(&path).expect("owner survives failed removal");
        assert_eq!(owner.state, "succeeded");
        assert!(!path.join(RUNTIME_TEMP_PIN_FILE).exists());
        let removed =
            cleanup_runtime_tmp_bounded(bounded_options(true, Some("homeboy-invocation-tmp")))
                .expect("sweep interrupted teardown");
        assert_eq!(removed.removed_count, 1, "{:?}", removed.rows);
        assert!(!path.exists());
        run_dir.cleanup();
    });
}

#[cfg(target_os = "linux")]
#[test]
fn reused_pid_without_matching_starttime_does_not_protect_run() {
    with_isolated_home(|_| {
        let (path, pin) = managed_run_temp_dir("homeboy-run-pid-reuse").expect("managed run");
        let mut owner = read_run_owner(&path).expect("owner");
        owner.owner_pid = std::process::id();
        owner.linux_starttime_ticks = Some(
            crate::process::linux_process_starttime_ticks(std::process::id())
                .expect("process identity")
                .expect("live process has Linux starttime identity")
                .saturating_add(1),
        );
        owner.created_at = "2000-01-01T00:00:00Z".to_string();
        write_run_owner(&path, &owner).expect("write owner");
        drop(pin);
        let mut options = bounded_options(true, Some("homeboy-run-pid-reuse"));
        options.older_than_days = 0;

        let output = cleanup_runtime_tmp_bounded(options).expect("cleanup");
        assert_eq!(output.removed_count, 1);
        assert!(!path.exists());
    });
}

#[cfg(not(target_os = "linux"))]
#[test]
fn persisted_linux_starttime_fails_closed_without_proc_identity() {
    with_isolated_home(|_| {
        let (path, pin) = managed_run_temp_dir("homeboy-run-pid-reuse").expect("managed run");
        let mut owner = read_run_owner(&path).expect("owner");
        owner.owner_pid = std::process::id();
        owner.linux_starttime_ticks = Some(1);
        owner.process_start_identity = None;
        owner.created_at = "2000-01-01T00:00:00Z".to_string();
        write_run_owner(&path, &owner).expect("write owner");
        drop(pin);
        let mut options = bounded_options(true, Some("homeboy-run-pid-reuse"));
        options.older_than_days = 0;

        let output = cleanup_runtime_tmp_bounded(options).expect("cleanup");
        assert_eq!(output.removed_count, 1);
        assert!(!path.exists());
    });
}

#[test]
fn corrupt_owner_metadata_is_quarantined_then_reclaimed() {
    with_isolated_home(|_| {
        let (path, pin) = managed_run_temp_dir("homeboy-run-corrupt").expect("managed run");
        drop(pin);
        fs::write(path.join(RUN_OWNER_FILE), b"not-json").expect("corrupt owner");

        let recent =
            cleanup_runtime_tmp_bounded(bounded_options(true, Some("homeboy-run-corrupt")))
                .expect("recent quarantine");
        assert_eq!(recent.removed_count, 0);
        assert!(recent.rows[0].reason.contains("quarantine grace"));

        fs::File::open(&path)
            .expect("open directory age")
            .set_modified(SystemTime::now() - CORRUPT_OWNER_GRACE - Duration::from_secs(1))
            .expect("backdate directory age");
        let stale = cleanup_runtime_tmp_bounded(bounded_options(true, Some("homeboy-run-corrupt")))
            .expect("stale quarantine");
        assert_eq!(stale.removed_count, 1);
        assert!(stale.rows[0].reason.contains("owner metadata is corrupt"));
        assert!(!path.exists());
    });
}

#[test]
fn stale_crashed_run_becomes_eligible() {
    with_isolated_home(|_| {
        let (path, pin) = managed_run_temp_dir("homeboy-run-crashed").expect("managed run");
        let mut owner = read_run_owner(&path).expect("owner");
        owner.owner_pid = u32::MAX;
        owner.created_at = "2000-01-01T00:00:00Z".to_string();
        write_run_owner(&path, &owner).expect("stale owner");
        drop(pin);
        fs::write(
            path.join(RUNTIME_TEMP_PIN_FILE),
            format!("{RUNTIME_TEMP_PIN_SCHEMA_LINE}\nowner_pid={}\n", u32::MAX),
        )
        .expect("dead pin");

        let output = cleanup_runtime_tmp_bounded(bounded_options(true, Some("homeboy-run")))
            .expect("cleanup stale run");
        assert_eq!(output.removed_count, 1);
        assert!(!path.exists());
    });
}

#[cfg(unix)]
#[test]
fn shared_caches_outlive_a_full_failed_run_budget() {
    use crate::engine::temp::SharedRuntimeCache;

    with_isolated_home(|_| {
        let root = owned_runtime_tmp_root();
        env::set_var(runtime_tmpdir_env(), root.path());
        let failed = failed_run("homeboy-run", 64);
        let make_cache = |name, days_idle: u64| {
            let cache = SharedRuntimeCache::acquire(name).expect("acquire cache");
            let path = cache.path().to_path_buf();
            fs::write(path.join("payload"), [0; 4096]).expect("cache payload");
            fs::File::open(path.join(RUN_OWNER_FILE))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(days_idle * 86_400))
                .unwrap();
            path
        };
        let recent = make_cache("recent", 40);
        let older = make_cache("older", 2);
        let idle = make_cache("idle", 40);
        drop(SharedRuntimeCache::acquire("recent").expect("refresh old cache"));
        let mut options = bounded_options(false, None);
        options.run_max_count = 1;
        options.run_max_bytes = path_storage_measure(&failed)
            .unwrap()
            .unwrap()
            .logical_bytes;
        options.managed_older_than_days = Some(30);
        let mut config = crate::defaults::load_config();
        config.retention.shared_store_max_bytes = u64::MAX;
        crate::defaults::save_config(&config).unwrap();

        let decision = |output: &RuntimeTempCleanupOutput, path: &Path, action, reason| {
            let row = output
                .rows
                .iter()
                .find(|row| row.path == path.to_string_lossy())
                .unwrap();
            assert_eq!(row.action, action, "{}: {}", path.display(), row.reason);
            assert!(
                row.reason.contains(reason),
                "{}: {}",
                path.display(),
                row.reason
            );
        };
        let dry = cleanup_runtime_tmp_bounded(options).expect("dry run within byte budget");
        decision(
            &dry,
            &recent,
            "skip",
            "cache is within idle age and byte retention",
        );
        decision(
            &dry,
            &older,
            "skip",
            "cache is within idle age and byte retention",
        );
        decision(&dry, &idle, "remove", "cache exceeded idle age retention");

        config.retention.shared_store_max_bytes = path_storage_measure(&recent)
            .unwrap()
            .unwrap()
            .logical_bytes;
        crate::defaults::save_config(&config).unwrap();
        for apply in [false, true] {
            options.apply = apply;
            let output = cleanup_runtime_tmp_bounded(options).expect("sweep over byte budget");
            let removed = if apply { "removed" } else { "remove" };
            decision(&output, &idle, removed, "cache exceeded idle age retention");
            decision(&output, &older, removed, "least recently used");
            decision(
                &output,
                &recent,
                "skip",
                "cache is within idle age and byte retention",
            );
            decision(
                &output,
                &failed,
                "skip",
                "failed run evidence is within bounded retention",
            );
        }
        assert!(recent.is_dir() && failed.is_dir());
        assert!(!idle.exists() && !older.exists());

        let lease = SharedRuntimeCache::acquire("recent").expect("hold cache lease");
        options.older_than_days = 0;
        options.prefix = Some("cache-");
        let protected = cleanup_runtime_tmp_bounded(options).expect("explicit cleanup with lease");
        decision(&protected, &recent, "skip", "cache is in use");
        assert!(recent.is_dir());
        drop(lease);
        let reclaimed =
            cleanup_runtime_tmp_bounded(options).expect("explicit cleanup without lease");
        decision(
            &reclaimed,
            &recent,
            "removed",
            "cache exceeded idle age retention",
        );
        assert!(!recent.exists());
    });
}

#[cfg(unix)]
#[test]
fn runtime_cleanup_reclaims_idle_legacy_dependency_download_cache() {
    use std::os::unix::fs::PermissionsExt;

    with_isolated_home(|_| {
        let legacy = paths::homeboy_data()
            .unwrap()
            .join("controller-state/dependency-download-cache");
        let provider = legacy.join("provider");
        let payload = provider.join("payload");
        fs::create_dir_all(&provider).unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&payload, "download").unwrap();
        let aged = SystemTime::now() - Duration::from_secs(8 * 86_400);
        let backdate = |path: &Path| fs::File::open(path).unwrap().set_modified(aged).unwrap();
        backdate(&legacy);
        backdate(&provider);

        let mut options = bounded_options(true, Some("dependency-download-cache"));
        options.older_than_days = 30;
        options.managed_older_than_days = Some(7);
        let recent = cleanup_runtime_tmp_bounded(options).unwrap();
        assert_eq!(recent.removed_count, 0);
        assert!(payload.is_file());
        backdate(&payload);
        let idle = cleanup_runtime_tmp_bounded(options).unwrap();
        assert_eq!(idle.removed_count, 1);
        assert!(!legacy.exists());
    });
}

#[test]
fn failed_runs_converge_under_count_and_byte_bounds() {
    with_isolated_home(|_| {
        let first = failed_run("homeboy-run-bound", 32);
        std::thread::sleep(Duration::from_millis(5));
        let second = failed_run("homeboy-run-bound", 64);
        let count_options = {
            let mut options = bounded_options(true, Some("homeboy-run-bound"));
            options.run_max_count = 1;
            options.limit = 1;
            options
        };

        // `limit` bounds candidates, not the retained run walked past to
        // reach them: one pass keeps the newest run and evicts the older one.
        let count_output = cleanup_runtime_tmp_bounded(count_options).expect("count pass");
        assert_eq!(count_output.totals.inspected_count, 2);
        assert_eq!(count_output.removed_count, 1);
        assert!(!first.exists() && second.exists());

        let mut byte_options = bounded_options(true, Some("homeboy-run-bound"));
        byte_options.run_max_bytes = 0;
        let byte_output = cleanup_runtime_tmp_bounded(byte_options).expect("byte cleanup");
        assert_eq!(byte_output.removed_count, 1);
        assert!(!first.exists() && !second.exists());
    });
}

#[test]
fn apply_reports_verified_bytes_and_is_idempotent() {
    with_isolated_home(|_| {
        let path = failed_run("homeboy-run-accounting", 257);
        let expected = path_storage_measure(&path)
            .expect("size")
            .expect("entry exists")
            .logical_bytes;
        let mut options = bounded_options(true, Some("homeboy-run-accounting"));
        options.older_than_days = 0;

        let applied = cleanup_runtime_tmp_bounded(options).expect("apply");
        assert_eq!(applied.removed_count, 1);
        assert_eq!(applied.totals.removed_size_bytes, expected);
        assert!(applied.verified_reclaimed_bytes <= applied.removed_allocated_bytes);
        assert!(!path.exists());

        let repeated = cleanup_runtime_tmp_bounded(options).expect("repeat apply");
        assert_eq!(repeated.removed_count, 0);
        assert_eq!(repeated.totals.removed_size_bytes, 0);
    });
}

#[test]
fn live_cleanup_lock_timeout_reports_typed_owner_and_remediation() {
    let root = tempfile::tempdir().expect("tempdir");
    let _first =
        super::super::cleanup_support::acquire_cleanup_lock(root.path(), "test.live-owner")
            .expect("first lock");

    let error = super::super::cleanup_support::acquire_cleanup_lock_with_policy(
        root.path(),
        "test.contender",
        1,
        Duration::from_secs(300),
    )
    .expect_err("live owner blocks contender");

    assert_eq!(error.code, crate::error::ErrorCode::CleanupCategoryLocked);
    let guidance = &error.details["runtime_cleanup_lock"];
    let owner = &guidance["owner"];
    assert_eq!(owner["operation"], "test.live-owner");
    assert!(owner.get("linux_starttime_ticks").is_some());
    assert!(owner["acquisition_age_ms"].is_u64());
    assert!(owner["lease_deadline_unix_ms"].is_u64());
    assert!(guidance["status_command"].is_string());
    assert!(guidance["watch_command"].is_string());
    assert!(guidance["remediation"]
        .as_str()
        .unwrap()
        .contains("do not delete the lock manually"));
}

#[test]
fn cleanup_lock_guidance_shell_quotes_metacharacter_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("runtime $; quote' tick`");
    fs::create_dir(&root).expect("runtime root");
    let _first = super::super::cleanup_support::acquire_cleanup_lock(&root, "test.owner")
        .expect("first lock");

    let error = super::super::cleanup_support::acquire_cleanup_lock_with_policy(
        &root,
        "test.contender",
        1,
        Duration::from_secs(300),
    )
    .expect_err("live owner blocks contender");
    let owner_path = root.join(CLEANUP_LOCK_DIR).join(CLEANUP_LOCK_OWNER_FILE);
    let quoted = crate::error::posix_quote_arg(&owner_path.display().to_string());
    assert_eq!(
        error.details["runtime_cleanup_lock"]["status_command"],
        format!("cat {quoted}")
    );
}

#[test]
fn cleanup_lock_owner_uses_cross_platform_start_identity() {
    let root = tempfile::tempdir().expect("tempdir");
    let lock = super::super::cleanup_support::acquire_cleanup_lock(root.path(), "test.owner")
        .expect("first lock");
    let owner: RuntimeTempCleanupLockOwner =
        serde_json::from_slice(&fs::read(lock.path.join(CLEANUP_LOCK_OWNER_FILE)).expect("owner"))
            .expect("owner json");
    assert_eq!(
        owner.process_start_identity,
        crate::process::process_start_identity(std::process::id())
            .expect("inspect current process")
    );
}

#[test]
fn cleanup_lock_owner_without_start_identity_uses_lease_window_for_retry_guidance() {
    let root = tempfile::tempdir().expect("tempdir");
    let first = super::super::cleanup_support::acquire_cleanup_lock(root.path(), "test.owner")
        .expect("first lock");
    let owner_path = first.path.join(CLEANUP_LOCK_OWNER_FILE);
    fs::write(
        &owner_path,
        format!(
            r#"{{"token":"unstamped","pid":{},"linux_starttime_ticks":null,"heartbeat_unix_ms":{}}}"#,
            std::process::id(),
            super::super::cleanup_support::unix_time_ms(),
        ),
    )
    .expect("unstamped owner");
    std::mem::forget(first);

    let error = super::super::cleanup_support::acquire_cleanup_lock_with_policy(
        root.path(),
        "test.contender",
        1,
        Duration::from_secs(300),
    )
    .expect_err("unstamped live owner blocks contender");
    let guidance = &error.details["runtime_cleanup_lock"];
    assert!(guidance["retry_after_ms"].as_u64().unwrap() > 20);
    assert!(guidance["owner"]["lease_deadline_unix_ms"].is_u64());
}

#[test]
fn concurrent_stale_reclaimers_leave_one_live_owner() {
    use std::sync::{mpsc, Barrier};

    let root = tempfile::tempdir().expect("tempdir");
    let first =
        super::super::cleanup_support::acquire_cleanup_lock(root.path(), "test.exited-owner")
            .expect("first lock");
    let owner_path = first.path.join(CLEANUP_LOCK_OWNER_FILE);
    let mut owner: RuntimeTempCleanupLockOwner =
        serde_json::from_slice(&fs::read(&owner_path).expect("owner")).expect("owner json");
    owner.pid = exited_pid();
    owner.linux_starttime_ticks = None;
    owner.process_start_identity = None;
    owner.heartbeat_unix_ms = 0;
    super::super::cleanup_support::write_cleanup_lock_owner(&owner_path, &owner)
        .expect("stale owner");
    std::mem::forget(first);

    let barrier = std::sync::Arc::new(Barrier::new(2));
    let (tx, rx) = mpsc::channel();
    for _ in 0..2 {
        let root = root.path().to_path_buf();
        let barrier = barrier.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            barrier.wait();
            tx.send(
                super::super::cleanup_support::acquire_cleanup_lock_with_policy(
                    &root,
                    "test.reclaimer",
                    2,
                    Duration::from_secs(1),
                ),
            )
            .expect("send result");
        });
    }
    drop(tx);
    let results = rx.into_iter().collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
}

#[test]
fn stale_reclaimer_cannot_remove_a_lock_reacquired_during_claim() {
    let root = tempfile::tempdir().expect("tempdir");
    let first =
        super::super::cleanup_support::acquire_cleanup_lock(root.path(), "test.exited-owner")
            .expect("first lock");
    let owner_path = first.path.join(CLEANUP_LOCK_OWNER_FILE);
    let mut owner: RuntimeTempCleanupLockOwner =
        serde_json::from_slice(&fs::read(&owner_path).expect("owner")).expect("owner json");
    owner.pid = exited_pid();
    owner.linux_starttime_ticks = None;
    owner.process_start_identity = None;
    owner.heartbeat_unix_ms = 0;
    super::super::cleanup_support::write_cleanup_lock_owner(&owner_path, &owner)
        .expect("stale owner");
    std::mem::forget(first);

    let claim = FsIndexLock::acquire_in(root.path(), CLEANUP_LOCK_CLAIM).expect("hold claim");
    let contender_root = root.path().to_path_buf();
    let contender = std::thread::spawn(move || {
        super::super::cleanup_support::acquire_cleanup_lock_with_policy(
            &contender_root,
            "test.reclaimer",
            1,
            Duration::from_secs(1),
        )
    });
    std::thread::sleep(Duration::from_millis(50));
    let lock_path = root.path().join(CLEANUP_LOCK_DIR);
    fs::remove_dir_all(&lock_path).expect("release old lock");
    fs::create_dir(&lock_path).expect("reacquire lock");
    let live = RuntimeTempCleanupLockOwner {
        schema: "homeboy/runtime-temp-cleanup-lock-owner/v1".to_string(),
        token: "reacquired".to_string(),
        pid: std::process::id(),
        linux_starttime_ticks: crate::process::linux_process_starttime_ticks(std::process::id())
            .ok()
            .flatten(),
        process_start_identity: crate::process::process_start_identity(std::process::id())
            .ok()
            .flatten(),
        operation: "test.reacquired".to_string(),
        acquired_unix_ms: super::super::cleanup_support::unix_time_ms(),
        heartbeat_unix_ms: super::super::cleanup_support::unix_time_ms(),
        lease_deadline_unix_ms: u64::MAX,
        progress: 0,
    };
    super::super::cleanup_support::write_cleanup_lock_owner(
        &lock_path.join(CLEANUP_LOCK_OWNER_FILE),
        &live,
    )
    .expect("live owner");
    drop(claim);

    assert!(contender.join().expect("contender join").is_err());
    assert!(lock_path.join(CLEANUP_LOCK_OWNER_FILE).exists());
}

#[test]
fn abandoned_allocation_staging_is_reclaimed_after_staleness() {
    with_isolated_home(|_| {
        let staging = runtime_root()
            .expect("runtime root")
            .join(format!("{ALLOCATION_STAGING_PREFIX}abandoned"));
        fs::create_dir(&staging).expect("staging directory");
        fs::write(staging.join("payload"), b"payload").expect("payload");
        fs::File::open(&staging)
            .expect("open staging")
            .set_modified(SystemTime::now() - CLEANUP_LOCK_STALE_AFTER - Duration::from_secs(1))
            .expect("backdate staging");

        let mut options = bounded_options(true, None);
        options.older_than_days = 0;
        let output = cleanup_runtime_tmp_bounded(options).expect("cleanup");
        assert_eq!(output.removed_count, 1);
        assert!(!staging.exists());
    });
}

/// The exact production shape from #14221: a lock left behind by a category
/// timeout, whose owner PID is gone but whose 300s lease is still in the
/// future. Reclaim must not wait the lease out — the owner is dead, so nothing
/// will ever release the lock or renew the lease.
///
/// The acquirer only retries for ~2s against a 300s lease, so requiring lease
/// expiry as well would leave every invocation leaking another dead-owner lock.
#[test]
fn cleanup_lock_from_exited_owner_is_reclaimed_while_its_lease_is_still_live() {
    let root = tempfile::tempdir().expect("tempdir");
    let first =
        super::super::cleanup_support::acquire_cleanup_lock(root.path(), "runtime-temp.cleanup")
            .expect("first lock");
    let owner_path = first.path.join(CLEANUP_LOCK_OWNER_FILE);
    let mut owner: RuntimeTempCleanupLockOwner =
        serde_json::from_slice(&fs::read(&owner_path).expect("owner record")).expect("owner json");
    owner.pid = exited_pid();
    owner.linux_starttime_ticks = None;
    owner.process_start_identity = None;
    // Heartbeated moments ago, so the lease has almost its full 300s left.
    owner.heartbeat_unix_ms = super::super::cleanup_support::unix_time_ms();
    owner.lease_deadline_unix_ms = owner
        .heartbeat_unix_ms
        .saturating_add(CLEANUP_LOCK_STALE_AFTER.as_millis() as u64);
    super::super::cleanup_support::write_cleanup_lock_owner(&owner_path, &owner)
        .expect("dead owner with a live lease");
    std::mem::forget(first);

    let reclaimed = super::super::cleanup_support::acquire_cleanup_lock_with_policy(
        root.path(),
        "test.reclaimer",
        CLEANUP_LOCK_ATTEMPTS,
        CLEANUP_LOCK_STALE_AFTER,
    )
    .expect("a dead owner must be reclaimed without waiting out its lease");
    drop(reclaimed);
}

/// A live owner is still protected. The relaxed reclaim must not let a
/// contender steal a lock whose recorded process is genuinely running.
#[test]
fn live_owner_is_not_reclaimed_by_the_relaxed_staleness_rule() {
    let root = tempfile::tempdir().expect("tempdir");
    let first =
        super::super::cleanup_support::acquire_cleanup_lock(root.path(), "runtime-temp.cleanup")
            .expect("first lock");
    let owner_path = first.path.join(CLEANUP_LOCK_OWNER_FILE);
    let mut owner: RuntimeTempCleanupLockOwner =
        serde_json::from_slice(&fs::read(&owner_path).expect("owner")).expect("owner json");
    // Lease long expired, but this process is demonstrably alive.
    owner.heartbeat_unix_ms = 0;
    owner.lease_deadline_unix_ms = 0;
    super::super::cleanup_support::write_cleanup_lock_owner(&owner_path, &owner)
        .expect("expired lease, live owner");

    let error = super::super::cleanup_support::acquire_cleanup_lock_with_policy(
        root.path(),
        "test.contender",
        2,
        Duration::from_secs(0),
    )
    .expect_err("a live owner keeps its lock even with an expired lease");
    assert_eq!(error.code, crate::error::ErrorCode::CleanupCategoryLocked);
    assert!(owner_path.exists(), "live owner's lock must survive");
    drop(first);
}

/// The lock is released when the sweep stops on its wall-clock budget, which
/// is the path the category timeout now takes instead of being SIGKILLed.
#[test]
fn budget_truncated_sweep_releases_its_cleanup_lock_and_resumes() {
    with_isolated_home(|_| {
        let root = runtime_root().expect("runtime root");
        for index in 0..4 {
            let path = failed_run(&format!("homeboy-run-budget-{index}"), 64);
            assert!(path.exists());
        }

        let mut options = bounded_options(true, None);
        options.older_than_days = 0;
        // Already spent: the sweep must stop at the first entry boundary.
        options.deadline = Some(std::time::Instant::now());
        let output = cleanup_runtime_tmp_bounded(options).expect("budget-truncated sweep returns");

        assert!(
            output.has_more,
            "a truncated sweep must report that work remains"
        );
        assert!(
            !root.join(CLEANUP_LOCK_DIR).exists(),
            "the cleanup lock must not survive a budget-truncated sweep"
        );

        // And the next invocation, with budget, still makes progress.
        options.deadline = None;
        let resumed = cleanup_runtime_tmp_bounded(options).expect("resumed sweep");
        assert!(resumed.removed_count > 0);
        assert!(!root.join(CLEANUP_LOCK_DIR).exists());
    });
}

fn exited_pid() -> u32 {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn short-lived process");
    let pid = child.id();
    child.wait().expect("wait short-lived process");
    pid
}

#[cfg(unix)]
#[test]
fn storage_accounting_handles_sparse_hardlink_and_symlink_entries() {
    use std::os::unix::fs::symlink;

    with_isolated_home(|_| {
        let path = runtime_temp_dir("homeboy-storage-accounting").expect("runtime dir");
        let sparse = path.join("sparse.bin");
        fs::File::create(&sparse)
            .expect("sparse file")
            .set_len(8 * 1024 * 1024)
            .expect("sparse length");
        fs::hard_link(&sparse, path.join("hardlink.bin")).expect("hardlink");
        symlink(&sparse, path.join("symlink.bin")).expect("symlink");
        let measure = path_storage_measure(&path)
            .expect("storage measure")
            .expect("entry exists");

        assert!(measure.logical_bytes >= 8 * 1024 * 1024);
        assert!(measure.logical_bytes < 16 * 1024 * 1024);
        assert!(measure.allocated_bytes < measure.logical_bytes);

        let output = cleanup_runtime_tmp_bounded(RuntimeTempCleanupOptions {
            older_than_days: 0,
            limit: 10,
            ..bounded_options(true, Some("homeboy-storage-accounting"))
        })
        .expect("cleanup");
        assert_eq!(output.removed_count, 1);
        assert_eq!(output.rows[0].allocated_bytes, measure.allocated_bytes);
        assert!(output.rows[0].verified_reclaimed_bytes <= measure.allocated_bytes);
        assert!(!path.exists());
    });
}

#[test]
fn concurrent_cleanup_serializes_and_removes_once() {
    with_isolated_home(|_| {
        let path = failed_run("homeboy-run-concurrent", 128);
        let mut options = bounded_options(true, Some("homeboy-run-concurrent"));
        options.older_than_days = 0;

        let first =
            std::thread::spawn(move || cleanup_runtime_tmp_bounded(options).expect("first"));
        let second =
            std::thread::spawn(move || cleanup_runtime_tmp_bounded(options).expect("second"));
        let outputs = [
            first.join().expect("first join"),
            second.join().expect("second join"),
        ];

        assert_eq!(
            outputs
                .iter()
                .map(|output| output.removed_count)
                .sum::<usize>(),
            1
        );
        assert!(!path.exists());
    });
}

#[test]
fn concurrent_shared_run_binding_preserves_every_invocation() {
    with_isolated_home(|_| {
        let (path, pin) = managed_run_temp_dir("homeboy-run-bind").expect("managed run");
        let threads = (0..12)
            .map(|index| {
                let path = path.clone();
                std::thread::spawn(move || {
                    bind_run_dir_owner(&path, None, Some(&format!("invocation-{index}")))
                        .expect("bind invocation");
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().expect("binding thread");
        }

        let owner = read_run_owner(&path).expect("owner");
        assert_eq!(owner.invocation_ids.len(), 12);
        for index in 0..12 {
            assert!(owner
                .invocation_ids
                .contains(&format!("invocation-{index}")));
        }
        drop(pin);
    });
}

#[test]
fn deletion_revalidation_blocks_invocation_bound_after_inspection() {
    with_isolated_home(|_| {
        let run_dir = super::super::super::run_dir::RunDir::create().expect("run dir");
        let path = run_dir.path().to_path_buf();
        fs::remove_file(path.join(RUNTIME_TEMP_PIN_FILE)).expect("remove pin");
        run_dir.finish(false);
        let inspected = read_run_owner(&path).expect("inspected owner");

        let invocation = super::super::super::invocation::InvocationGuard::acquire(
            &run_dir,
            &super::super::super::invocation::InvocationRequirements::default(),
        )
        .expect("late invocation binding");
        let protection = managed_deletion_protection(&path, &inspected, u64::MAX)
            .expect("ownership change protects deletion");

        assert!(
            protection.contains("ownership changed") || protection.contains("invocation lease")
        );
        assert!(path.exists());
        drop(invocation);
    });
}

#[test]
fn unmanaged_only_cleanup_pages_with_cursor() {
    with_isolated_home(|_| {
        let runtime_tmp = owned_runtime_tmp_root();
        env::set_var(runtime_tmpdir_env(), runtime_tmp.path());
        for index in 0..3 {
            let path = runtime_temp_dir(&format!("homeboy-unmanaged-page-{index}"))
                .expect("unmanaged directory");
            fs::write(path.join("payload"), b"payload").expect("payload");
        }
        let mut cursor = None;
        let mut names = Vec::new();
        loop {
            let mut options = bounded_options(false, Some("homeboy-unmanaged-page"));
            options.older_than_days = 0;
            options.limit = 1;
            options.cursor = cursor.as_deref();
            let page = cleanup_runtime_tmp_bounded(options).expect("cleanup page");
            assert_eq!(page.totals.inspected_count, 1);
            names.push(page.rows[0].name.clone());
            if !page.has_more {
                assert!(page.next_cursor.is_none());
                break;
            }
            cursor = page.next_cursor;
            assert!(cursor.is_some());
        }
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 3);
    });
}

#[cfg(unix)]
#[test]
fn external_hardlink_is_not_reported_as_reclaimable_allocation() {
    with_isolated_home(|home| {
        let path = runtime_temp_dir("homeboy-external-hardlink").expect("runtime dir");
        let payload = path.join("payload.bin");
        fs::write(&payload, vec![b'x'; 64 * 1024]).expect("payload");
        let external = home.path().join("external-link.bin");
        fs::hard_link(&payload, &external).expect("external hardlink");

        assert_eq!(
            path_storage_measure(&payload)
                .expect("payload measure")
                .expect("payload exists")
                .allocated_bytes,
            0
        );
        let output = cleanup_runtime_tmp_bounded(RuntimeTempCleanupOptions {
            older_than_days: 0,
            limit: 10,
            ..bounded_options(true, Some("homeboy-external-hardlink"))
        })
        .expect("cleanup");
        assert_eq!(output.removed_count, 1);
        assert!(external.exists());
        assert!(output.verified_reclaimed_bytes <= output.removed_allocated_bytes);
    });
}

/// The reported bug, end to end.
///
/// #14384: `TMPDIR` was a short symlink onto a
/// `homeboy-invocation-tmp-<uuid>-<nanos>` directory, ~74 bytes of name before
/// any root. Every workload that canonicalizes its temp root before creating
/// sockets — WP Codebox's native MariaDB provider does it as part of a
/// symlink-free containment proof — got a path that could not hold a socket.
/// Binding through `realpath` is the assertion the old contract could not pass.
#[cfg(unix)]
#[test]
fn exported_tmpdir_holds_a_socket_after_canonicalization() {
    use std::os::unix::net::UnixListener;

    with_isolated_home(|_| {
        let data_root = owned_runtime_tmp_root();
        env::set_var(runtime_tmpdir_env(), data_root.path());

        let run_dir = super::super::super::run_dir::RunDir::create().expect("run dir");
        let invocation = super::super::super::invocation::InvocationGuard::acquire(
            &run_dir,
            &super::super::super::invocation::InvocationRequirements::default(),
        )
        .expect("invocation");

        let exported = invocation.context().tmp_dir;
        let canonical = exported
            .canonicalize()
            .expect("canonicalize exported TMPDIR");
        let socket = canonical.join("server.sock");
        assert!(
            socket.as_os_str().len() < 108,
            "socket path under the resolved TMPDIR must fit sun_path: {} bytes ({})",
            socket.as_os_str().len(),
            socket.display()
        );
        let listener =
            UnixListener::bind(&socket).expect("bind a socket under the resolved TMPDIR");

        // The durable owner still lives on the data volume (#11125) — the fix buys
        // socket safety by shortening the name, not by moving the bytes.
        assert!(
            canonical.starts_with(data_root.path().canonicalize().expect("data root")),
            "durable temp must stay on the data volume: {}",
            canonical.display()
        );
        // The uuid and the creation time left the directory name; they are still
        // recorded where cleanup actually reads them.
        let owner = read_run_owner(&canonical).expect("owner record");
        assert!(!owner.owner_id.is_empty());
        assert!(!owner.created_at.is_empty());
        assert_eq!(owner.producer.as_deref(), Some("invocation"));
        assert_eq!(owner.placement, None, "default placement is the data root");

        drop(listener);
        drop(invocation);
        run_dir.cleanup();
    });
}

/// A data root too long for even a 10-byte name degrades placement instead of
/// handing out a `TMPDIR` no socket can live under.
#[cfg(unix)]
#[test]
fn a_data_root_over_budget_falls_back_to_the_short_runtime_root() {
    use std::os::unix::net::UnixListener;

    with_isolated_home(|home| {
        // Deep enough that no invocation name fits the sockaddr_un budget beneath
        // it — the long-$HOME host the fallback exists for.
        let long_data_root = home.path().join("d".repeat(80));
        fs::create_dir_all(&long_data_root).expect("long data root");
        env::set_var(runtime_tmpdir_env(), &long_data_root);
        let invocation_root =
            crate::engine::invocation::invocation_runtime_root().expect("invocation runtime root");

        let run_dir = super::super::super::run_dir::RunDir::create().expect("run dir");
        let invocation = super::super::super::invocation::InvocationGuard::acquire(
            &run_dir,
            &super::super::super::invocation::InvocationRequirements::default(),
        )
        .expect("invocation");

        let exported = invocation.context().tmp_dir;
        let canonical = exported
            .canonicalize()
            .expect("canonicalize exported TMPDIR");
        assert!(
            canonical.starts_with(invocation_root.canonicalize().expect("runtime root")),
            "over-budget data root must degrade to the short runtime root: {}",
            canonical.display()
        );
        // No alias: the owner is already short, so nothing is indirected.
        assert!(
            !fs::symlink_metadata(&exported)
                .expect("exported metadata")
                .file_type()
                .is_symlink(),
            "a fallback-placed owner is exported directly"
        );
        let listener = UnixListener::bind(canonical.join("server.sock"))
            .expect("bind a socket under the fallback TMPDIR");

        let owner = read_run_owner(&canonical).expect("owner record");
        assert_eq!(
            owner.placement.as_deref(),
            Some("invocation-runtime-root"),
            "the degradation must be recorded so cleanup and operators can see it"
        );

        drop(listener);
        drop(invocation);
        run_dir.cleanup();
    });
}

/// #20914: an isolated home is always too deep, and its bulk temp belongs on
/// the host's data volume rather than in memory-backed `/tmp`.
#[cfg(unix)]
#[test]
fn a_data_root_over_budget_prefers_the_inherited_host_runtime_root() {
    with_isolated_home(|home| {
        let long_data_root = home.path().join("d".repeat(80));
        env::set_var(runtime_tmpdir_env(), &long_data_root);
        let host = owned_runtime_tmp_root();
        let _host_env =
            crate::test_support::EnvVarGuard::set(super::HOST_RUNTIME_TMPDIR_ENV, host.path());
        let host_root = host.path().canonicalize().unwrap();
        // A second level of isolation passes the same host root on.
        assert_eq!(super::host_runtime_tmp_root().as_deref(), Some(host.path()));

        let run_dir = super::super::super::run_dir::RunDir::create().expect("run dir");
        let invocation = super::super::super::invocation::InvocationGuard::acquire(
            &run_dir,
            &super::super::super::invocation::InvocationRequirements::default(),
        )
        .expect("invocation");
        let workload = RuntimeTempOwner::allocate("gate", "test").expect("workload temp");
        let exported = [
            invocation.context().tmp_dir,
            PathBuf::from(&workload.child_env_vars()[0].1),
        ];
        let resolved = exported.clone().map(|path| path.canonicalize().unwrap());
        for path in exported.iter().chain(&resolved) {
            crate::engine::invocation::enforce_path_budget(path).expect("socket-safe TMPDIR");
        }
        for path in &resolved {
            assert!(path.starts_with(&host_root), "{}", path.display());
            assert_eq!(
                read_run_owner(path).unwrap().placement.as_deref(),
                Some("host-runtime-root")
            );
            fs::write(path.join("payload.bin"), vec![b'x'; 4096]).unwrap();
        }

        // The host sweeps this root as its own.
        env::set_var(runtime_tmpdir_env(), host.path());
        let mut options = bounded_options(true, None);
        options.older_than_days = 0;
        assert_eq!(
            cleanup_runtime_tmp_bounded(options).unwrap().removed_count,
            0
        );
        drop(workload);
        drop(invocation);
        assert!(exported
            .iter()
            .all(|alias| fs::symlink_metadata(alias).is_err()));
        assert!(resolved.iter().all(|path| !path.exists()));

        run_dir.cleanup();
    });
}

/// A host root that is itself too deep is not aliased; the last resort is used.
#[cfg(unix)]
#[test]
fn an_over_budget_host_runtime_root_is_not_used() {
    with_isolated_home(|home| {
        let deep = home.path().join("d".repeat(80));
        env::set_var(runtime_tmpdir_env(), &deep);
        let _host_env = crate::test_support::EnvVarGuard::set(
            super::HOST_RUNTIME_TMPDIR_ENV,
            deep.join("host"),
        );
        assert_eq!(super::host_runtime_tmp_root(), None);
        let (path, _pin, placement) =
            socket_safe_run_temp_dir("0123456789", "gate", None).expect("last resort");
        assert_eq!(placement, TempPlacement::InvocationRuntimeRoot);
        assert!(path.starts_with(crate::engine::invocation::invocation_runtime_root().unwrap()));
    });
}

/// Cleanup has to find fallback-placed bytes, and must not mistake a live
/// invocation's state directories — siblings in the same root, with no owner
/// record — for strays.
#[cfg(unix)]
#[test]
fn cleanup_spares_live_fallback_invocation_dirs() {
    with_isolated_home(|home| {
        let long_data_root = home.path().join("d".repeat(80));
        fs::create_dir_all(&long_data_root).expect("long data root");
        env::set_var(runtime_tmpdir_env(), &long_data_root);

        let run_dir = super::super::super::run_dir::RunDir::create().expect("run dir");
        let invocation = super::super::super::invocation::InvocationGuard::acquire(
            &run_dir,
            &super::super::super::invocation::InvocationRequirements::default(),
        )
        .expect("invocation");
        let context = invocation.context();
        let fallback_owner = context.tmp_dir.clone();
        let state_dir = context.state_dir.clone();
        let artifact_dir = context.artifact_dir.clone();
        fs::write(fallback_owner.join("payload.bin"), vec![b'x'; 4096]).expect("payload");

        let mut options = bounded_options(true, None);
        options.older_than_days = 0;

        // While the invocation is live nothing under the shared root is reclaimed.
        let live = cleanup_runtime_tmp_bounded(options).expect("live sweep");
        assert_eq!(live.removed_count, 0);
        assert!(fallback_owner.exists());
        assert!(state_dir.exists());
        assert!(artifact_dir.exists());
        assert!(
            !live
                .rows
                .iter()
                .any(|row| row.path == state_dir.display().to_string()
                    || row.path == artifact_dir.display().to_string()),
            "live invocation directories must not be inspected as runtime-temp strays"
        );

        drop(invocation);
        assert!(!state_dir.exists(), "invocation teardown removes STATE_DIR");

        assert!(
            !fallback_owner.exists(),
            "teardown removes the fallback owner"
        );

        run_dir.cleanup();
    });
}

/// A constant stream of fresh failed runs must not hide the old reclaimable
/// ones behind it. The managed walk is newest-first (count retention keeps the
/// newest runs), so with more fresh retained runs than one page, a pass that
/// only inspects its first page never reaches the age-expired entries at the
/// tail. Live: 20 newest rows, all `skip`, `planned_count: 0`, while 6,890
/// entries were idle for days and 290 GB was reclaimable.
#[test]
fn bounded_pass_reaches_old_eligible_runs_behind_fresh_retained_page() {
    with_isolated_home(|_| {
        let runtime_tmp = owned_runtime_tmp_root();
        env::set_var(runtime_tmpdir_env(), runtime_tmp.path());
        let stale_time = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
        let mut old = Vec::new();
        for _ in 0..2 {
            let path = failed_run("homeboy-run-backlog", 64);
            let mut owner = read_run_owner(&path).expect("owner");
            owner.created_at = stale_time.clone();
            owner.completed_at = Some(stale_time.clone());
            write_run_owner(&path, &owner).expect("age owner");
            old.push(path);
        }
        // Allocated later, so they sort ahead of the old runs.
        let mut fresh = Vec::new();
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(2));
            fresh.push(failed_run("homeboy-run-backlog", 64));
        }

        // Exactly how the aggregate dry run calls it: no cursor, a page
        // smaller than the fresh retained set.
        let mut options = bounded_options(false, None);
        options.limit = 2;
        let planned = cleanup_runtime_tmp_bounded(options).expect("dry run");
        for path in &old {
            assert!(
                planned
                    .rows
                    .iter()
                    .any(|row| row.path == path.display().to_string() && row.action == "remove"),
                "old eligible run was not planned by a bounded pass: {} (rows: {:?})",
                path.display(),
                planned
                    .rows
                    .iter()
                    .map(|row| (&row.name, &row.action, &row.reason))
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(planned.planned_count, 2);

        // A smaller candidate budget pages through the backlog by cursor; the
        // resumed page carries the retained accounting and plans the rest.
        let mut paged = options;
        paged.limit = 1;
        let first_page = cleanup_runtime_tmp_bounded(paged).expect("first page");
        assert_eq!(first_page.planned_count, 1);
        assert!(first_page.has_more);
        let cursor = first_page.next_cursor.clone().expect("cursor");
        paged.cursor = Some(&cursor);
        let second_page = cleanup_runtime_tmp_bounded(paged).expect("second page");
        assert_eq!(second_page.planned_count, 1);
        let planned_names = first_page
            .rows
            .iter()
            .chain(&second_page.rows)
            .filter(|row| row.action == "remove")
            .map(|row| row.path.clone())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            planned_names,
            old.iter()
                .map(|path| path.display().to_string())
                .collect::<std::collections::BTreeSet<_>>()
        );

        options.apply = true;
        let applied = cleanup_runtime_tmp_bounded(options).expect("apply");
        assert_eq!(applied.removed_count, 2);
        assert!(old.iter().all(|path| !path.exists()));
        assert!(fresh.iter().all(|path| path.exists()));
    });
}

/// An expired run entry holding `files` files.
fn eligible_entry(prefix: &str, files: usize) -> PathBuf {
    let (path, pin) = managed_run_temp_dir(prefix).expect("managed");
    for index in 0..files {
        fs::write(path.join(format!("file-{index}")), b"payload").expect("payload");
    }
    let mut owner = read_run_owner(&path).expect("owner");
    owner.state = "succeeded".to_string();
    owner.owner_pid = u32::MAX;
    owner.completed_at = Some("2000-01-01T00:00:00Z".to_string());
    write_run_owner(&path, &owner).expect("write completed owner");
    drop(pin);
    path
}

/// #20938: the lock itself needs an inode, so cleanup could not start on the
/// filesystem that most needed it. `usize::MAX` never frees one; the smaller
/// count frees one part way through the first entry.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn cleanup_reclaims_expired_entries_and_keeps_live_ones_without_a_free_inode() {
    use super::super::inode_free_lock::test_seam::exhaust_inodes;

    for failures in [usize::MAX, 3] {
        with_isolated_home(|_| {
            let root = owned_runtime_tmp_root();
            env::set_var(runtime_tmpdir_env(), root.path());
            let expired = [
                eligible_entry("homeboy-expired-a", 4),
                eligible_entry("homeboy-expired-b", 4),
            ];
            let (live, _pin) = managed_run_temp_dir("homeboy-live").expect("live entry");

            let exhausted = exhaust_inodes(failures);
            let output = cleanup_runtime_tmp_bounded(bounded_options(true, Some("homeboy-")))
                .expect("cleanup starts without a free inode");
            drop(exhausted);

            assert_eq!(output.removed_count, 2, "{:?}", output.rows);
            assert!(expired.iter().all(|path| !path.exists()));
            assert!(live.join(RUNTIME_TEMP_PIN_FILE).exists());
            assert!(!root.path().join(CLEANUP_LOCK_DIR).exists());
        });
    }
}

/// Both layouts are the same directory, so they exclude each other whichever
/// side took the lock first.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_cleaner_without_a_free_inode_and_an_ordinary_one_exclude_each_other() {
    use super::super::cleanup_support::{
        acquire_cleanup_lock_with_policy, remove_runtime_tmp_tree,
    };
    use super::super::inode_free_lock::test_seam::exhaust_inodes;

    let root = tempfile::tempdir().expect("tempdir");
    let acquire = |operation| {
        acquire_cleanup_lock_with_policy(root.path(), operation, 1, CLEANUP_LOCK_STALE_AFTER)
    };
    let entry = root.path().join("entry");
    fs::create_dir(&entry).expect("entry");
    fs::write(entry.join("a"), b"a").expect("file");
    fs::write(entry.join("b"), b"b").expect("file");
    let metadata = fs::symlink_metadata(&entry).expect("metadata");

    let exhausted = exhaust_inodes(usize::MAX);
    let starved = acquire("test.starved").expect("nothing holds the lock");
    drop(exhausted);

    // An ordinary cleaner got there first: the starved one deletes nothing.
    let ordinary = acquire("test.ordinary").expect("ordinary lock");
    let refused = starved
        .remove_entry(&entry, &metadata, remove_runtime_tmp_tree)
        .expect_err("the lock is held");
    assert_eq!(refused.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(entry.join("a").exists() && entry.join("b").exists());
    assert_eq!(
        fs::symlink_metadata(&entry).expect("entry").modified().ok(),
        metadata.modified().ok(),
        "a refused entry keeps its age"
    );
    let exhausted = exhaust_inodes(usize::MAX);
    acquire("test.starved-late").expect_err("a held lock blocks a starved cleaner too");
    drop(exhausted);
    drop(ordinary);

    // The starved cleaner takes it with its first removal and then holds it.
    let exhausted = exhaust_inodes(1);
    starved
        .remove_entry(&entry, &metadata, remove_runtime_tmp_tree)
        .expect("remove as lock");
    drop(exhausted);
    assert!(!entry.exists());
    let blocked = acquire("test.ordinary").expect_err("the starved cleaner holds the lock");
    assert_eq!(
        blocked.details["runtime_cleanup_lock"]["owner"]["operation"],
        "test.starved"
    );
    drop(starved);
    acquire("test.ordinary").expect("released");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_dead_owner_is_recovered_without_a_free_inode() {
    use super::super::cleanup_support as support;
    use super::super::inode_free_lock::test_seam::exhaust_inodes;

    let root = tempfile::tempdir().expect("tempdir");
    let first = support::acquire_cleanup_lock(root.path(), "test.dead").expect("first lock");
    let owner_path = first.path.join(CLEANUP_LOCK_OWNER_FILE);
    let mut owner: RuntimeTempCleanupLockOwner =
        serde_json::from_slice(&fs::read(&owner_path).expect("owner")).expect("owner json");
    owner.pid = exited_pid();
    owner.linux_starttime_ticks = None;
    owner.process_start_identity = None;
    support::write_cleanup_lock_owner(&owner_path, &owner).expect("dead owner");
    std::mem::forget(first);

    let _exhausted = exhaust_inodes(usize::MAX);
    support::acquire_cleanup_lock_with_policy(
        root.path(),
        "test.starved",
        2,
        CLEANUP_LOCK_STALE_AFTER,
    )
    .expect("dead owner recovered");
    assert_eq!(fs::read_dir(root.path()).expect("root").count(), 0);
}
