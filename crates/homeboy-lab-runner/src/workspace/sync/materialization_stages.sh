# Inputs are set by materialization_stages::scan. Only the reserved, exact
# mktemp names are eligible; never follow a symlink into or out of scratch.
# shellcheck disable=SC2154
export LC_ALL=C
[ ! -L "$root" ] && [ -d "$root" ] || exit 0
now=$(date +%s) || exit 1
deadline=$((now + budget))
candidates=0
last=

legacy_idle() {
    # Pre-upgrade stages have no lease. Require both a process probe and a
    # recursive open-file probe; inability to inspect them is not inactivity.
    command -v lsof >/dev/null 2>&1 && command -v timeout >/dev/null 2>&1 || return 1
    processes=$(ps -eo pid=,ppid=,args=) || return 1
    printf '%s\n' "$processes" | STAGE_PATH="$dir" SCRATCH_ROOT="$root" awk -v self="$$" -v parent="${PPID:-0}" '
        $1 != self && $1 != parent && $2 != self &&
            (index($0, ENVIRON["STAGE_PATH"]) ||
             index($0, ENVIRON["SCRATCH_ROOT"] "/.materialization.XXXXXXXX")) { found=1 }
        END { exit found ? 1 : 0 }
    ' || return 1
    files=$(timeout 1 lsof -t +D "$dir" 2>&1)
    [ "$?" -eq 1 ] && [ -z "$files" ]
}

row() { printf '%s\t%s\t%s\t%s\n' "$1" "$name" "$age" "${2:-0}"; }

inspect() (
    age=0
    [ ! -L "$root" ] && [ ! -L "$dir" ] && [ -d "$dir" ] || { row unknown; exit; }
    mtime=$(stat -c %Y "$dir" 2>/dev/null || stat -f %m "$dir" 2>/dev/null) || { row unknown; exit; }
    age=$((now - mtime))
    case "$name" in
        .materialization.owned.*)
            [ "$age" -ge "$min_age" ] || { row young; exit; }
            command -v flock >/dev/null 2>&1 || { row unknown; exit; }
            exec 9<"$dir"
            flock -n -E 75 -x 9
            case "$?" in 0) ;; 75) row live; exit ;; *) row unknown; exit ;; esac
            [ "$dir" -ef /dev/fd/9 ] && [ ! -L "$dir" ] || { row unknown; exit; }
            # The record is published only after the writer takes the lock.
            # Numeric PID is diagnostic; the lock avoids PID reuse and also
            # detects children still working after the recorded PID dies.
            if [ -f "$dir/.owner" ] && [ ! -L "$dir/.owner" ]; then
                record=$(head -c 128 "$dir/.owner" 2>/dev/null) || { row unknown; exit; }
                pid=${record##*pid=}
                case "$pid" in ''|0|*[!0-9]*) row unknown; exit ;; esac
                [ "$record" = "$(printf 'attempt=%s\npid=%s' "${name##*.}" "$pid")" ] || { row unknown; exit; }
                reason=dead
            elif [ ! -e "$dir/.owner" ] && [ ! -L "$dir/.owner" ]; then
                # The shell may have died between mktemp and writing its owner.
                [ "$age" -ge "$legacy_age" ] || { row young; exit; }
                reason=unpublished
            else
                row unknown; exit
            fi ;;
        *)
            [ "$age" -ge "$legacy_age" ] || { row young; exit; }
            legacy_idle || { row unknown; exit; }
            reason=legacy ;;
    esac

    # Measurement is advisory. Don't let a large tree stall the page.
    blocks=$(timeout 1 du -sk "$dir" 2>/dev/null) || blocks=0
    blocks=${blocks%%[!0-9]*}
    if [ "$apply" -ne 1 ]; then
        row "candidate:$reason" "$blocks"
    elif { { [ "$reason" != legacy ] && [ "$dir" -ef /dev/fd/9 ]; } ||
           { [ "$reason" = legacy ] && legacy_idle; }; } &&
         [ ! -L "$root" ] && [ ! -L "$dir" ] && rm -rf "$dir"; then
        row "removed:$reason" "$blocks"
    else
        row "failed:$reason" "$blocks"
    fi
)

for dir in "$root"/.materialization.*; do
    name=${dir##*/}
    suffix=${name#.materialization.}
    suffix=${suffix#owned.}
    case "$suffix" in ''|*[!a-zA-Z0-9]*) continue ;; esac
    [ "${#suffix}" -eq 8 ] || continue
    # Same C-locale ordering as the glob, including when the cursor was deleted.
    # shellcheck disable=SC3012
    [ -z "$after" ] || [ "$dir" \> "$after" ] || continue
    if [ "$candidates" -ge "$limit" ] || { [ -n "$last" ] && [ "$(date +%s)" -ge "$deadline" ]; }; then
        printf '__partial__\n'
        break
    fi
    # A writer can finish and unlink its stage before we open the descriptor.
    result=$(inspect) || result=$(age=0; row unknown)
    printf '%s\n' "$result"
    case "$result" in candidate:*|removed:*|failed:*) candidates=$((candidates + 1)) ;; esac
    last=$dir
done
