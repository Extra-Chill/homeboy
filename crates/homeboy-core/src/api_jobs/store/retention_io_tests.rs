use super::*;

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
        .durable_job_transaction(old.id, |inner| {
            inner.jobs.get_mut(&old.id).unwrap().job.finished_at_ms = Some(1);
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
