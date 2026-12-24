//! The triggers this Homeboy version declares, and the repair of a store that
//! carries others.
//!
//! A trigger outlives the build that created it, so one left behind by a build
//! that was never released keeps changing or refusing writes (#21233).

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use rusqlite::{Connection, Transaction, TransactionBehavior};

use super::{cook_scheduler_migration, run_payload_migration, schema, sqlite_error};
use crate::api_jobs::sql_store::{JOB_RETENTION_SCHEMA, TERMINAL_TOTALS_SCHEMA};
use crate::Result;

const OPERATION: &str = "inspect observation store triggers";

/// Every trigger in the store at `connection`, with its table.
const TRIGGERS_QUERY: &str = "SELECT name, tbl_name FROM sqlite_master WHERE type = 'trigger'";

/// Lowercase names, because SQLite identifiers ignore case.
struct Declared {
    tables: HashSet<String>,
    triggers: HashSet<String>,
}

/// Read the names out of the DDL that builds a real store. A module that
/// creates triggers must add its DDL here. Executing the DDL in an empty
/// database would say the same, but takes some 20 ms of every process.
fn declared() -> &'static Declared {
    static DECLARED: OnceLock<Declared> = OnceLock::new();
    DECLARED.get_or_init(|| {
        let keep_triggers = run_payload_migration::typed_field_triggers();
        let ddl = schema::BASELINE.into_iter().chain([
            JOB_RETENTION_SCHEMA,
            TERMINAL_TOTALS_SCHEMA,
            &keep_triggers,
        ]);
        let mut declared = Declared {
            tables: HashSet::new(),
            triggers: HashSet::new(),
        };
        for ddl in ddl {
            declared.tables.extend(created_names(ddl, "CREATE TABLE "));
            declared
                .triggers
                .extend(created_names(ddl, "CREATE TRIGGER "));
        }
        declared
    })
}

fn created_names<'a>(ddl: &'a str, create: &'a str) -> impl Iterator<Item = String> + 'a {
    ddl.split(create).skip(1).map(|rest| {
        rest.trim_start_matches("IF NOT EXISTS ")
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect::<String>()
            .to_ascii_lowercase()
    })
}

/// The names among `triggers` (name and table) that sit on a table of this
/// schema without being declared by this version.
///
/// Empty for a store another schema version wrote, and for one whose rows a
/// newer Homeboy already repaired: its triggers are that version's to judge.
pub fn undeclared_triggers(
    schema_version: i64,
    data_version: i64,
    triggers: impl IntoIterator<Item = (String, String)>,
) -> Vec<String> {
    if schema_version != schema::SCHEMA_VERSION
        || data_version > run_payload_migration::REPAIRED_VERSION
    {
        return Vec::new();
    }
    let declared = declared();
    let mut undeclared: Vec<String> = triggers
        .into_iter()
        .filter(|(name, table)| {
            declared.tables.contains(&table.to_ascii_lowercase())
                && !declared.triggers.contains(&name.to_ascii_lowercase())
        })
        .map(|(name, _)| name)
        .collect();
    undeclared.sort();
    undeclared
}

fn undeclared_in(connection: &Connection) -> Result<Vec<String>> {
    let triggers = connection
        .prepare(TRIGGERS_QUERY)
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(sqlite_error(OPERATION))?;
    Ok(undeclared_triggers(
        schema::current_schema_version(connection)?,
        cook_scheduler_migration::data_version(connection).map_err(sqlite_error(OPERATION))?,
        triggers,
    ))
}

/// Drop every undeclared trigger in one transaction. Without any, this only
/// reads.
pub(super) fn drop_undeclared(connection: &Connection, path: &Path) -> Result<()> {
    let found = undeclared_in(connection)?;
    if found.is_empty() {
        return Ok(());
    }
    if schema::is_guarded_from_dev_build(path)? {
        // The installed Homeboy may declare triggers this build does not know.
        crate::log_status!(
            "store",
            "Development build left undeclared triggers in {}: {}",
            path.display(),
            found.join(", ")
        );
        return Ok(());
    }
    const DROP: &str = "drop undeclared observation store triggers";
    let tx = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)
        .map_err(sqlite_error(DROP))?;
    // Another process may have repaired or upgraded the store meanwhile.
    let dropped = undeclared_in(&tx)?;
    for name in &dropped {
        tx.execute_batch(&format!("DROP TRIGGER \"{}\"", name.replace('"', "\"\"")))
            .map_err(sqlite_error(DROP))?;
    }
    tx.commit().map_err(sqlite_error(DROP))?;
    if !dropped.is_empty() {
        crate::log_status!(
            "store",
            "Dropped triggers this Homeboy does not declare from {}: {}",
            path.display(),
            dropped.join(", ")
        );
    }
    Ok(())
}
