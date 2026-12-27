use super::*;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};

// Model one minute at two durable progress events per second, alternating
// handles so every update sees the generation advanced by its peer. The
// optional #20855 fixture must be a closed, checkpointed ledger copy.
#[test]
fn peer_progress_wal_is_bounded() {
    const UPDATES: usize = 120;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(crate::paths::OBSERVATION_DB_FILENAME);
    if let Some(seed) = std::env::var_os("HOMEBOY_RETENTION_BENCH_LEDGER") {
        std::fs::copy(seed, &path).unwrap();
    }
    let first = JobStore::open_without_reconciliation(&path).unwrap();
    let second = JobStore::open_without_reconciliation(&path).unwrap();
    let a = first.create("first writer");
    let b = second.create("second writer");
    first.start(a.id).unwrap();
    second.start(b.id).unwrap();
    for store in [&first, &second] {
        let guard = store.persistence.as_ref().unwrap().connection().unwrap();
        guard
            .as_ref()
            .unwrap()
            .execute_batch("PRAGMA wal_autocheckpoint = 0; PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let page_size = {
        let guard = first.persistence.as_ref().unwrap().connection().unwrap();
        guard
            .as_ref()
            .unwrap()
            .query_row("PRAGMA page_size", [], |row| row.get::<_, u64>(0))
            .unwrap()
    };
    let frame_size = page_size + 24;
    let wal_path = path.with_extension("sqlite-wal");
    let mut end = 0;
    for tick in 0..UPDATES {
        let (store, id) = if tick % 2 == 0 {
            (&first, a.id)
        } else {
            (&second, b.id)
        };
        store
            .handle(id)
            .progress(serde_json::json!({"tick": tick}))
            .unwrap();
        let next_end = std::fs::metadata(&wal_path).unwrap().len();
        let bytes = next_end - end;
        assert!(
            bytes > 0 && bytes <= 20 * frame_size + 32,
            "tick {tick}: {bytes} WAL bytes"
        );
        end = next_end;
    }
    // The first handle's in-memory view predates the last peer commit.
    let reader = JobStore::open_without_reconciliation(&path).unwrap();
    for id in [a.id, b.id] {
        let events = reader.events(id).unwrap();
        assert!(events
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence));
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == JobEventKind::Progress)
                .count(),
            UPDATES / 2
        );
    }

    // No checkpoint or WAL reuse during the sample. Attribute each appended
    // frame by the page's final B-tree owner (including its indexes).
    let guard = first.persistence.as_ref().unwrap().connection().unwrap();
    let conn = guard.as_ref().unwrap();
    let mut statement = conn
        .prepare(
            "SELECT pageno, COALESCE(sqlite_schema.tbl_name, dbstat.name)
         FROM dbstat LEFT JOIN sqlite_schema ON sqlite_schema.name = dbstat.name",
        )
        .unwrap();
    let owners: HashMap<u32, String> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut wal = std::fs::File::open(wal_path).unwrap();
    assert_eq!((end - 32) % frame_size, 0);
    let mut bytes_by_table = BTreeMap::new();
    let mut distinct_pages = HashSet::new();
    for offset in (32..end).step_by(frame_size as usize) {
        wal.seek(SeekFrom::Start(offset)).unwrap();
        let mut page = [0; 4];
        wal.read_exact(&mut page).unwrap();
        let page = u32::from_be_bytes(page);
        distinct_pages.insert(page);
        let owner = owners.get(&page).map_or("unmapped", String::as_str);
        *bytes_by_table.entry(owner).or_insert(0) += frame_size;
    }
    let (_, frames, checkpointed): (u32, u64, u64) = conn
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(frames, (end - 32) / frame_size);
    assert_eq!(checkpointed, frames);
    eprintln!("{UPDATES} progress events: {end} WAL bytes (32-byte header + {bytes_by_table:?}); {checkpointed} frames processed in one checkpoint across {} distinct WAL pages", distinct_pages.len());
    assert!(bytes_by_table.keys().all(|table| matches!(
        *table,
        "daemon_job_events" | "daemon_jobs" | "daemon_store_state" | "sqlite_schema" | "unmapped"
    )));
}

// Run with HOMEBOY_RETENTION_BENCH_LEDGER pointing at a copy of the #20855
// synthetic ledger. Otherwise seed a smaller fixture for the regression.
#[test]
fn retention_io_tracks_changed_jobs_not_protected_payloads() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(crate::paths::OBSERVATION_DB_FILENAME);
    let external = std::env::var_os("HOMEBOY_RETENTION_BENCH_LEDGER");
    if let Some(seed) = &external {
        std::fs::copy(seed, &path).unwrap();
    }
    let store = JobStore::open_without_reconciliation(&path).unwrap();
    let old = store.create("old result");
    store.start(old.id).unwrap();
    store.complete(old.id, None).unwrap();
    let live = store.create("live job");
    store.start(live.id).unwrap();
    let persistence = store.persistence.as_ref().unwrap();
    let mut guard = persistence.connection().unwrap();
    let connection = guard.as_mut().unwrap();
    let now = timestamp_ms() as i64;
    let tx = connection.transaction().unwrap();
    if external.is_some() {
        tx.execute("UPDATE daemon_jobs SET body = json_set(body, '$.job.updated_at_ms', ?1, '$.job.finished_at_ms', ?1) WHERE active = 0", [now]).unwrap();
    } else {
        tx.execute(
            "WITH RECURSIVE history(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM history WHERE n < 2500)
             INSERT INTO daemon_jobs (job_id, status, active, created_at_ms, updated_at_ms, body)
             SELECT printf('00000000-0000-0000-0000-%012d', n), 'succeeded', 0, ?1, ?1,
                    json_object('job', json_object('finished_at_ms', ?1), 'payload', hex(zeroblob(4096))) FROM history",
            [now],
        ).unwrap();
    }
    tx.commit().unwrap();
    drop(guard);

    let measure = |label, operation: &dyn Fn()| {
        let db_status = |verb, reset| {
            let guard = persistence.connection().unwrap();
            let conn = guard.as_ref().unwrap();
            let (mut current, mut high) = (0, 0);
            // SAFETY: The connection owns the handle and is locked for this call.
            assert_eq!(
                unsafe {
                    rusqlite::ffi::sqlite3_db_status(
                        conn.handle(),
                        verb,
                        &mut current,
                        &mut high,
                        reset,
                    )
                },
                rusqlite::ffi::SQLITE_OK
            );
            current
        };
        {
            let guard = persistence.connection().unwrap();
            let conn = guard.as_ref().unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint = 0; PRAGMA shrink_memory;").unwrap();
        }
        db_status(rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS, 1);
        operation();
        let misses = db_status(rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS, 0);
        let wal = std::fs::metadata(path.with_extension("sqlite-wal"))
            .unwrap()
            .len();
        eprintln!("{label}: {wal} WAL bytes, {misses} cache misses");
        (wal, misses)
    };
    let peer = JobStore::open_without_reconciliation(&path).unwrap();
    peer.create("peer generation bump");
    let (append_wal, _) = measure("event after peer commit", &|| {
        store
            .append_event(
                live.id,
                JobEventKind::Stdout,
                Some("measurement".into()),
                None,
            )
            .unwrap();
    });
    let (idle_wal, idle_misses) = measure("nothing eligible", &|| {
        store.compact_retained_history().unwrap()
    });
    store
        .durable_job_transaction(old.id, |stored| {
            stored.job.finished_at_ms = Some(1);
            Ok(())
        })
        .unwrap();
    let (compact_wal, compact_misses) = measure("remove one aged job", &|| {
        store.compact_retained_history().unwrap()
    });
    assert!(store.get(old.id).is_err());
    assert!((1..128 * 1024).contains(&append_wal));
    assert_eq!(idle_wal, 0);
    assert!(idle_misses < 100, "idle poll must skip history");
    assert!((1..128 * 1024).contains(&compact_wal));
    assert!(
        compact_misses < 100,
        "one eviction must not scan protected history"
    );

    let guard = persistence.connection().unwrap();
    let connection = guard.as_ref().unwrap();
    let expected = connection
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(octet_length(j.body) + COALESCE((
            SELECT SUM(octet_length(e.body)) FROM daemon_job_events e WHERE e.job_id = j.job_id
        ), 0)), 0) FROM daemon_jobs j WHERE j.active = 0",
            [],
            |row| Ok((row.get::<_, usize>(0)?, row.get::<_, usize>(1)?)),
        )
        .unwrap();
    assert_eq!(
        sql_store::terminal_totals(connection, &path).unwrap(),
        expected
    );
}

/// A progress save costs its own job, however many live jobs and submissions
/// share the store (#21074).
#[test]
fn event_append_serializes_only_its_own_job() {
    const OTHERS: usize = 50;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(crate::paths::OBSERVATION_DB_FILENAME);
    let store = JobStore::open_without_reconciliation(&path).unwrap();
    for n in 0..OTHERS {
        store.create(format!("live job {n}"));
    }
    store
        .durable_transaction(|inner| {
            for n in 0..OTHERS {
                inner.controller_submissions.insert(
                    format!("submission {n}"),
                    Shared::from(ControllerJobSubmission {
                        fingerprint: "fingerprint".into(),
                        job_id: Uuid::new_v4(),
                        terminal_job: None,
                    }),
                );
            }
            Ok(())
        })
        .unwrap();
    let job = store.create("appending job");
    store.start(job.id).unwrap();

    let before = sql_store::ROWS_SERIALIZED.get();
    store
        .append_event(job.id, JobEventKind::Progress, None, None)
        .unwrap();
    assert_eq!(sql_store::ROWS_SERIALIZED.get() - before, 1);

    // The narrow commit leaves the other rows and the sync state intact: a
    // whole-store commit that changes nothing afterwards writes nothing.
    let committed = sql_store::store_generation_at_path(&path).unwrap();
    store.durable_transaction(|_| Ok(())).unwrap();
    assert_eq!(
        sql_store::store_generation_at_path(&path).unwrap(),
        committed
    );
    let reopened = JobStore::open_without_reconciliation(&path).unwrap();
    let inner = reopened.inner.lock().unwrap();
    assert_eq!(inner.jobs.len(), OTHERS + 1);
    assert_eq!(inner.controller_submissions.len(), OTHERS);
}

/// About 600 KB of small values, like the checkpoint of a long workflow.
fn long_checkpoint() -> Value {
    (0..6_000)
        .map(|step| {
            serde_json::json!({
                "key": format!("step-{step}"),
                "phase": "succeeded",
                "output": {"exit_code": 0, "note": "x".repeat(32)},
            })
        })
        .collect()
}

fn seed_one_long_workflow(path: &Path) -> (Uuid, Vec<Uuid>) {
    let store = JobStore::open_without_reconciliation(path).unwrap();
    let large = store.create("controller.workflow").id;
    store
        .durable_job_transaction(large, |stored| {
            stored.controller_job = Some(
                serde_json::from_value(serde_json::json!({
                    "job_type": "workflow",
                    "version": 1,
                    "request": {},
                    "public_request": {},
                    "request_digest": "digest",
                    "checkpoint": long_checkpoint(),
                }))
                .unwrap(),
            );
            Ok(())
        })
        .unwrap();
    let small = (0..8).map(|_| store.create("small").id).collect();
    (large, small)
}

/// A transaction costs what it changes: one long workflow in the store must
/// not be copied into every write, and a pass that changes nothing writes and
/// serializes nothing (#21269).
#[test]
fn a_transaction_serializes_only_the_jobs_it_changes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(crate::paths::OBSERVATION_DB_FILENAME);
    let (large, small) = seed_one_long_workflow(&path);

    let store = JobStore::open_without_reconciliation(&path).unwrap();
    let measure = |transaction: &dyn Fn()| {
        let rows = sql_store::ROWS_SERIALIZED.get();
        let generation = sql_store::store_generation_at_path(&path).unwrap();
        transaction();
        (
            sql_store::ROWS_SERIALIZED.get() - rows,
            sql_store::store_generation_at_path(&path).unwrap() != generation,
        )
    };
    let idle: [(&str, &dyn Fn()); 3] = [
        ("no-op", &|| store.durable_transaction(|_| Ok(())).unwrap()),
        ("cancellations", &|| {
            store.reconcile_controller_cancellations().unwrap()
        }),
        ("retention", &|| store.compact_retained_history().unwrap()),
    ];
    for (name, pass) in idle {
        assert_eq!(measure(pass), (0, false), "idle {name} pass");
    }
    let one: [(&str, &dyn Fn()); 2] = [
        ("a changed job", &|| {
            store
                .durable_transaction(|inner| {
                    inner.jobs.get_mut(&small[0]).unwrap().job.stale_reason =
                        Some("changed".into());
                    Ok(())
                })
                .unwrap()
        }),
        ("a new job", &|| {
            store.create("small");
        }),
    ];
    for (name, change) in one {
        assert_eq!(measure(change), (1, true), "{name}");
    }

    // A failed mutation leaves the view and its baseline as they were, so the
    // next pass has nothing to write.
    store
        .durable_transaction(|inner| -> Result<()> {
            inner.jobs.remove(&large);
            inner.jobs.get_mut(&small[0]).unwrap().job.stale_reason = None;
            Err(Error::internal_unexpected("refused"))
        })
        .unwrap_err();
    assert_eq!(measure(idle[0].1), (0, false), "after a failed mutation");
    store.fail_next_durable_writes(1);
    store
        .durable_transaction(|inner| {
            inner.jobs.remove(&large);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(measure(idle[0].1), (0, false), "after a failed commit");
    let reopened = JobStore::open_without_reconciliation(&path).unwrap();
    for view in [&store, &reopened] {
        assert_eq!(
            view.get(small[0]).unwrap().stale_reason.as_deref(),
            Some("changed")
        );
        let inner = view.inner.lock().unwrap();
        let workflow = inner.jobs[&large].controller_job.as_ref().unwrap();
        assert_eq!(workflow.checkpoint.as_ref().unwrap(), &long_checkpoint());
    }
}
