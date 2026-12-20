use super::{checks, common, types::RunnerCheck, SshClient};
use std::collections::BTreeMap;

// Linux stat identifies the filesystem containing the directory, not just a
// mount at that path. du measures allocated blocks and never crosses mounts.
// Skip top-level Homeboy-owned trees; do not assume Unix uid means run ownership.
const MEASURE: &str = r#"
set -eu
device=$(stat -c '%d' -- .)
complete=true
for entry in ./* ./.[!.]* ./..?*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    if [ ! -L "$entry" ] && [ -f "$entry/.homeboy-run-owner-v1.json" ]; then continue; fi
    if ! entry_device=$(stat -c '%d' -- "$entry" 2>/dev/null); then
        complete=false
        continue
    fi
    [ "$entry_device" = "$device" ] || continue
    if size=$(du -sx -B1 -- "$entry" 2>/dev/null); then
        printf '%s\n' "${size%%[[:space:]]*}"
    else
        complete=false
    fi
done
printf '%s\n' "$complete"
"#;

fn probe() -> String {
    let measure = common::shell_word(MEASURE);
    format!(
        r#"set -eu
if [ "$(uname -s)" != Linux ]; then printf 'unsupported\n'; exit 0; fi
# Do not inspect the doctor process's own job scratch.
cd /tmp
path=$(pwd -P)
set -- $(stat -f -c '%T %S %b' -- .)
printf '%s\t%s\t' "$1" "$(($2 * $3))"
# Keep the capacity result even when the walk runs out of time.
timeout 2s sh -c {measure} | awk '
    /^[0-9]+$/ {{ bytes += $1 }}
    /^true$/ {{ complete = 1 }}
    END {{ printf "%.0f\t%s\t", bytes, complete ? "true" : "false" }}'
printf '%s\n' "$path"
"#
    )
}

pub(super) fn local() -> RunnerCheck {
    report(common::local_command_line("sh", &["-c", &probe()]))
}

pub(super) fn remote(client: &SshClient) -> RunnerCheck {
    report(common::remote_line(client, &probe()))
}

fn report(line: Option<String>) -> RunnerCheck {
    const ID: &str = "disk.system_temp";
    // The reported Lab outage filled a 45 GiB mount; smaller mounts have
    // even less headroom for multiple concurrent verification jobs.
    const SMALL_TMPFS_BYTES: u64 = 64 * 1024 * 1024 * 1024;
    if line.as_deref() == Some("unsupported") {
        return checks::ok(ID, "System tmpfs check is Linux-only".into(), None);
    }
    if let Some((kind, capacity, bytes, complete, path)) = line.as_deref().and_then(parse) {
        let details = BTreeMap::from([
            ("path".into(), path.into()),
            ("filesystem".into(), kind.into()),
            ("capacity_bytes".into(), capacity.to_string()),
            ("unowned_bytes".into(), bytes.to_string()),
            ("measurement_complete".into(), complete.to_string()),
        ]);
        let qualifier = if complete { "" } else { "at least " };
        let message = format!("System temp {path} ({kind}, {capacity} bytes capacity) contains {qualifier}{bytes} bytes outside Homeboy-owned trees");
        if kind == "tmpfs" && capacity < SMALL_TMPFS_BYTES {
            return checks::warning_with_details(
                ID,
                format!("Small tmpfs: {message}"),
                Some("Keep runner scratch on disk and inspect legacy temp files before removing them".into()),
                details,
            );
        }
        return checks::ok_with_details(ID, message, details);
    }
    checks::warning(ID, "System temp usage could not be measured".into(), None)
}

fn parse(line: &str) -> Option<(&str, u64, u64, bool, &str)> {
    let mut fields = line.splitn(5, '\t');
    Some((
        fields.next()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?,
    ))
}
