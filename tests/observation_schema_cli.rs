use std::process::Command;

use homeboy_core::observation::store::CURRENT_SCHEMA_VERSION;
use homeboy_core::paths::observation_db_in_root;
use rusqlite::Connection;

#[test]
fn runs_list_reports_newer_store_without_suggesting_deletion() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let path = observation_db_in_root(&data);
    let found = CURRENT_SCHEMA_VERSION + 1;
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY)")
        .unwrap();
    db.execute("INSERT INTO schema_migrations VALUES (?1)", [found])
        .unwrap();
    drop(db);
    let before = std::fs::read(&path).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_homeboy"))
        .args(["runs", "list"])
        .env("HOME", home.path())
        .env("HOMEBOY_DATA_DIR", &data)
        .env("HOMEBOY_CONFIG_ROOT", home.path().join("config"))
        .env("HOMEBOY_DAEMON_STATE_DIR", home.path().join("daemon"))
        .output()
        .unwrap();
    let response = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{response}");
    assert!(
        response.contains("observation_store.newer_schema"),
        "{response}"
    );
    assert!(
        response.contains(&format!("schema version {found}")),
        "{response}"
    );
    assert!(
        response.contains(&format!("version {CURRENT_SCHEMA_VERSION} supported")),
        "{response}"
    );
    assert!(response.contains("homeboy upgrade"), "{response}");
    assert!(
        response.contains("homeboy runner refresh-homeboy <runner>"),
        "{response}"
    );
    assert!(!response.to_lowercase().contains("delete"), "{response}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
