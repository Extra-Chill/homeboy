# Invoked at the provider root. Arguments after the generated prelude are
# the original install argv. All readers, publishers and sweepers use the
# same bounded set of lock files; never unlink a lock inode.
# The generated prelude assigns these variables before this fragment runs.
# shellcheck shell=sh disable=SC2154,SC2329

lock_fd() {
    if command -v flock >/dev/null 2>&1; then
        flock "$@"
    else
        # macOS ships Perl but not the flock utility. Lock the inherited
        # open file description, which the calling shell keeps alive.
        perl -MFcntl=:flock -e '
            open(my $fh, "<&=$ARGV[1]") or exit 1;
            exit(flock($fh, LOCK_EX | ($ARGV[0] eq "-n" ? LOCK_NB : 0)) ? 0 : 1);
        ' -- "$@"
    fi
}
set -u
original_umask=$(umask)
umask 077

if [ -n "$download_env" ] && mkdir -p "$download_dir"; then
    export "$download_env=$download_dir"
fi

run_uncached() {
    if [ "$mode" = online ]; then umask "$original_umask"; exec "$@"; fi
    exit 1
}

if ! { [ -n "$identity" ] && mkdir -p "$cache"; }; then
    run_uncached "$@"
fi
# Fingerprint the inputs in the materialized workspace, not the controller
# checkout (which can move after snapshot capture).
key=$(fingerprint) || run_uncached "$@"
case "$key" in *[!a-f0-9]*) run_uncached "$@" ;; esac
[ "${#key}" = 64 ] || run_uncached "$@"
bucket="$cache/${key%"${key#??}"}"
mkdir -p "$bucket" || run_uncached "$@"
archive="$bucket/$key.tar"

# Opportunistic TTL sweep. Skip buckets in use; an interrupted publisher's
# temporary archive is reaped by the same rule as an unused complete archive.
(
    lock_fd -n 8 || exit 0
    if [ -f "$cache/.sweep" ] && [ -n "$(find "$cache/.sweep" -mmin -60 -print)" ]; then
        exit 0
    fi
    # Legacy v1 archives were atomically renamed and are no longer read by v2.
    if [ -d "$cache/../hydration" ]; then
        find "$cache/../hydration" -maxdepth 1 -type f \( -name '*.tar' -o -name '.hydrate.*' \) -mmin "+$ttl_minutes" -delete
    fi
    for candidate in "$cache"/??; do
        [ -d "$candidate" ] || continue
        (
            lock_fd -n 9 || exit 0
            find "$candidate" -maxdepth 1 -type f \( -name '*.tar' -o -name '.hydrate.*' \) -mmin "+$ttl_minutes" -delete
        ) 9>"$candidate/.lock" || :
    done
    touch "$cache/.sweep"
) 8>"$cache/.sweep.lock" || :

exec 9>"$bucket/.lock"
lock_fd -x 9 || run_uncached "$@" 9>&-
# Expire this entry even if the hourly sweep skipped its busy bucket.
find "$archive" -type f -mmin "+$ttl_minutes" -delete 2>/dev/null || :

stage=
tmp=
trap '[ -z "$stage" ] || rm -rf -- "$stage"; [ -z "$tmp" ] || rm -f -- "$tmp"' EXIT

safe_output_parent() {
    parent=${1%/*}
    while [ "$parent" != . ]; do
        [ ! -L "$parent" ] && { [ ! -e "$parent" ] || [ -d "$parent" ]; } || return 1
        parent=${parent%/*}
    done
}

if [ -f "$archive" ]; then
    # Never merge into an existing tree. Restore only into a private checkout
    # with absent outputs, then expose the validated tree before returning.
    if operation=absent output_paths; then
        stage=$(mktemp -d .homeboy-deps.XXXXXX) || exit 1
        if tar -xf "$archive" -C "$stage" && (cd "$stage" && outputs_ready); then
            operation=move output_paths || exit 1
            touch "$archive" || :
            printf '\n%s\n' "$hit_marker"
            (umask "$original_umask"; after_restore) 9>&-
            exit "$?"
        fi
        rm -rf -- "$stage"
        stage=
        rm -f -- "$archive"
    else
        # Do not overwrite a pre-existing tree or publish from this checkout.
        run_uncached "$@" 9>&-
    fi
fi

[ "$mode" = online ] || exit 1
operation=absent output_paths || run_uncached "$@" 9>&-
printf '%s\n' "$miss_marker"
# Keep the lease in this shell, not in the package manager or its descendants.
(umask "$original_umask"; exec "$@") 9>&- || exit "$?"
outputs_ready || exit 0
# A command that changed its own inputs must not populate the old key.
[ "$(fingerprint)" = "$key" ] || exit 0
if tmp=$(mktemp "$bucket/.hydrate.XXXXXX"); then
    if operation=pack output_paths && mv -f -- "$tmp" "$archive"; then tmp=; fi
fi
exit 0
