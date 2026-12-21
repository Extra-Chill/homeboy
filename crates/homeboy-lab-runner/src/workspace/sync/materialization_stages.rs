//! Runner-side transfer stages are scratch, not published workspaces.
use super::*;

const STAGE_CURSOR_PREFIX: &str = "materialization:";
const STAGE_OWNER_DEAD: &str = "materialization_stage_owner_dead";
const LEGACY_STAGE_IDLE: &str = "legacy_materialization_stage_idle";

pub(super) fn setup_command(root: &str) -> String {
    let scratch = posix_quote_arg(&format!("{}/.homeboy-tmp", root.trim_end_matches('/')));
    format!(
        "scratch={scratch}; report_capacity() {{ \
             p=\"$scratch\"; while [ ! -e \"$p\" ] && [ \"$p\" != / ] && [ \"$p\" != . ]; do p=$(dirname \"$p\"); done; \
             LC_ALL=C df -Pk \"$p\" 2>/dev/null | awk 'NR==2 {{print \"homeboy capacity bytes_kib=\" $4}}' >&2; \
             LC_ALL=C df -Pi \"$p\" 2>/dev/null | awk 'NR==1 {{inode_only=($2==\"Inodes\")}} NR==2 && inode_only && $2+0>0 {{print \"homeboy capacity inodes=\" $4}}' >&2; \
         }}; \
         LC_ALL=C mkdir -p \"$scratch\" || {{ report_capacity; exit 1; }}; [ ! -L \"$scratch\" ]; \
         owned=; if command -v flock >/dev/null 2>&1; then owned=.owned; fi; \
         stage=$(LC_ALL=C mktemp -d \"$scratch/.materialization$owned.XXXXXXXX\") || {{ stage=''; report_capacity; exit 1; }}; \
         if [ -n \"$owned\" ]; then exec 9<\"$stage\"; flock -x 9; [ \"$stage\" -ef /dev/fd/9 ]; fi; \
         printf 'attempt=%s\\npid=%s\\n' \"${{stage##*.}}\" \"$$\" > \"$stage/.owner\" || {{ report_capacity; exit 1; }}"
    )
}

/// Run inspection and deletion in one shell so the exclusive lock on the
/// stage directory covers both. The writer's descriptor is inherited by tar
/// and Homeboy, so losing the wrapper PID does not expose a surviving child.
pub(super) fn scan(
    root: &Path,
    cursor: Option<&str>,
    options: &RunnerWorkspacePruneOptions,
    limit: usize,
    run: impl FnOnce(&str) -> CommandOutput,
) -> Result<PruneCandidateScan> {
    let root = root.join(".homeboy-tmp");
    let after = match cursor {
        Some(cursor) => match cursor.strip_prefix(STAGE_CURSOR_PREFIX) {
            Some(cursor) => decode_prune_cursor(&root, cursor)?,
            None => return Ok(PruneCandidateScan::default()),
        },
        None => PathBuf::new(),
    };
    let command = format!(
        "root={root}; after={after}; min_age={age}; legacy_age={legacy_age}; limit={limit}; apply={apply}; budget={budget};\n{script}",
        root = posix_quote_arg(&root.to_string_lossy()),
        after = posix_quote_arg(&after.to_string_lossy()),
        age = options.min_age_hours.saturating_mul(3600).min(i64::MAX as u64),
        legacy_age = options.min_age_hours.saturating_mul(3600).clamp(UNOWNED_ENTRY_MIN_AGE_SECONDS, i64::MAX as u64),
        apply = u8::from(options.apply),
        budget = prune_scan_budget(options).as_secs(),
        script = include_str!("materialization_stages.sh"),
    );
    // Use sh even when the SSH account's login shell rejects unmatched globs.
    let output = run(&format!("sh -c {}", posix_quote_arg(&command)));
    if !output.success {
        return Err(invalid_prune_scan(&format!(
            "a materialization stage error: {}",
            output.stderr.trim()
        )));
    }
    let mut scan = PruneCandidateScan::default();
    let mut last = None;
    for line in output.stdout.lines() {
        if line == "__partial__" {
            scan.continuation_cursor = Some(
                last.take()
                    .ok_or_else(|| invalid_prune_scan("a stage page without a cursor"))?,
            );
            break;
        }
        let fields: Vec<_> = line.split('\t').collect();
        let [state, name, age, blocks] = fields.as_slice() else {
            return Err(invalid_prune_scan("an invalid materialization stage row"));
        };
        let suffix = name
            .strip_prefix(".materialization.owned.")
            .or_else(|| name.strip_prefix(".materialization."));
        if !suffix.is_some_and(|suffix| {
            suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        }) {
            return Err(invalid_prune_scan("an invalid materialization stage name"));
        }
        let path = root.join(name);
        let remote_path = path.display().to_string();
        scan.scanned_workspace_count += 1;
        last = Some(format!(
            "{STAGE_CURSOR_PREFIX}{}",
            encode_prune_cursor(&path)
        ));
        match *state {
            "young" | "live" | "unknown" => {
                *scan
                    .retained
                    .entry(format!("materialization_stage_{state}"))
                    .or_default() += 1;
                continue;
            }
            _ => {}
        }
        let (action, owner) = state
            .split_once(':')
            .ok_or_else(|| invalid_prune_scan("an invalid materialization stage action"))?;
        let reason = match owner {
            "dead" => STAGE_OWNER_DEAD,
            "legacy" => LEGACY_STAGE_IDLE,
            "unpublished" => "materialization_stage_setup_abandoned",
            _ => return Err(invalid_prune_scan("an invalid materialization stage owner")),
        };
        let entry = RunnerWorkspacePruneEntry {
            remote_path,
            source_path: String::new(),
            run_id: None,
            job_id: None,
            sync_mode: None,
            snapshot_identity: None,
            age_seconds: age.parse().unwrap_or(0),
            bytes: blocks.parse::<u64>().unwrap_or(0).saturating_mul(1024),
            inodes: None,
            owner: "materialization_stage".into(),
            reason: reason.into(),
            liveness: liveness("inactive", vec![reason.into()]),
        };
        match action {
            "removed" => scan.removed_stages.push(entry.clone()),
            "candidate" => (),
            "failed" => scan.failed_stages.push(RunnerWorkspacePruneSkippedEntry {
                remote_path: entry.remote_path.clone(),
                reason: "could not remove materialization stage".into(),
            }),
            _ => {
                return Err(invalid_prune_scan(
                    "an invalid materialization stage outcome",
                ))
            }
        }
        scan.stage_candidates.push(entry);
    }
    if scan.stage_candidates.len() >= limit {
        scan.continuation_cursor = scan.continuation_cursor.or(last);
    }
    Ok(scan)
}

pub(super) fn is_cursor(cursor: &str) -> bool {
    cursor.starts_with(STAGE_CURSOR_PREFIX)
}
