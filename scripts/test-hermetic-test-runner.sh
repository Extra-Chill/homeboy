#!/bin/sh
# Focused regression tests for the globally configured Cargo test runner.
# Each invocation has an independent external alarm: this test must remain
# bounded even if the runner regresses.
set -eu

root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
runner="$root/scripts/nextest-hermetic-test-environment.sh"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/homeboy-hermetic-runner-test.XXXXXX")"

cleanup_known_descendants() {
    for pid_file in "$scratch"/*descendant-pid; do
        [ -f "$pid_file" ] || continue
        IFS="$(printf '\t')" read -r pid started < "$pid_file" || continue
        [ -n "$started" ] || continue
        current="$(/bin/ps -p "$pid" -o lstart= 2>/dev/null || true)"
        [ "$current" = "$started" ] || continue
        kill -TERM "$pid" 2>/dev/null || true
        sleep 1
        current="$(/bin/ps -p "$pid" -o lstart= 2>/dev/null || true)"
        [ "$current" = "$started" ] && kill -KILL "$pid" 2>/dev/null || true
    done
}

trap 'cleanup_known_descendants; rm -rf "$scratch"' EXIT HUP INT TERM

run_bounded() {
    perl -e 'alarm shift @ARGV; exec @ARGV or die "exec: $!\n"' 8 "$runner" "$@"
}

# Replay the environment injected by runner exec. The test process establishes
# its own transport context after startup, rather than inheriting this job's.
HOMEBOY_SOURCE_SNAPSHOT_JSON='{"outer":"snapshot"}' \
HOMEBOY_LAB_OFFLOAD_JSON='{"outer":"offload"}' \
HOMEBOY_RUNNER_HOSTED_EXEC=1 HOMEBOY_RUNNER_PLACEMENT_RESOLVED=1 \
HOMEBOY_RUNNER_ID=outer-runner HOMEBOY_LAB_RUNNER_ID=outer-runner \
HOMEBOY_LAB_EXECUTION_RUNNER_ID=outer-runner HOMEBOY_CALLER_CONTEXT=outer-caller \
HOMEBOY_RUNNER_JOB_ID=outer-job HOMEBOY_RUNNER_CHILD_RESERVATION=outer-reservation \
HOMEBOY_RUNNER_JOB_EXECUTION_CONTEXT_ID=outer-context \
run_bounded perl -e '
    for my $name (@ARGV) {
        die "outer transport leaked into test: $name\n" if exists $ENV{$name};
    }
' HOMEBOY_SOURCE_SNAPSHOT_JSON HOMEBOY_LAB_OFFLOAD_JSON \
    HOMEBOY_RUNNER_HOSTED_EXEC HOMEBOY_RUNNER_PLACEMENT_RESOLVED \
    HOMEBOY_RUNNER_ID HOMEBOY_LAB_RUNNER_ID HOMEBOY_LAB_EXECUTION_RUNNER_ID \
    HOMEBOY_RUNNER_JOB_ID HOMEBOY_RUNNER_CHILD_RESERVATION \
    HOMEBOY_RUNNER_JOB_EXECUTION_CONTEXT_ID \
    HOMEBOY_CALLER_CONTEXT

# Read-only tests must not see the operator home, XDG roots, or product env.
HOMEBOY_RUN_ID=outer HOMEBOY_CONFIG_ROOT=/operator/config \
HOMEBOY_DATA_DIR=/operator/data HOMEBOY_TRANSIENT_WORKSPACE_MARKERS=outer \
XDG_CONFIG_HOME=/operator/xdg run_bounded sh -c '
    [ "$HOME" = "$TMPDIR/home" ] &&
    [ "$XDG_CONFIG_HOME" = "$HOME/.config" ] &&
    [ "$XDG_DATA_HOME" = "$HOME/.local/share" ] &&
    [ "$XDG_CACHE_HOME" = "$HOME/.cache" ] &&
    [ "$XDG_STATE_HOME" = "$HOME/.local/state" ] &&
    [ "$XDG_RUNTIME_DIR" = "$HOME/run" ] &&
    [ -d "$XDG_RUNTIME_DIR" ] &&
    [ -z "${HOMEBOY_RUN_ID+x}" ] &&
    [ -z "${HOMEBOY_CONFIG_ROOT+x}" ] &&
    [ -z "${HOMEBOY_DATA_DIR+x}" ] &&
    [ -z "${HOMEBOY_TRANSIENT_WORKSPACE_MARKERS+x}" ] &&
    [ -n "$CARGO_HOME" ] && [ -n "$RUSTUP_HOME" ]
' || { echo "runner inherited operator state" >&2; exit 1; }

# A normal run must not fork the shell helpers it used to need for setup.
mkdir "$scratch/bin"
: > "$scratch/helper-calls"
for helper in dirname id mktemp env cut grep mkdir chmod; do
    real=$(command -v "$helper")
    printf '#!%s\necho %s >> "%s"\nexec "%s" "$@"\n' \
        "$(command -v sh)" "$helper" "$scratch/helper-calls" "$real" > "$scratch/bin/$helper"
done
chmod +x "$scratch/bin/"*
PATH="$scratch/bin:$PATH" run_bounded /bin/true
if [ -s "$scratch/helper-calls" ]; then
    echo "runner started setup helpers:" >&2
    cat "$scratch/helper-calls" >&2
    exit 1
fi

started="$(date +%s)"
run_bounded sh -c 'printf "%s" "$TMPDIR" > "$1"; exit 0' sh "$scratch/clean-tmp"
elapsed=$(( $(date +%s) - started ))
[ "$elapsed" -lt 3 ]
clean_tmp="$(<"$scratch/clean-tmp")"
[ ! -e "$clean_tmp" ]

# Sealed fixture directories are removed too, and a run removes what a killed
# run left behind days ago while leaving a recent one alone.
test_tmp_parent="${clean_tmp%/*}"
stale_run="$test_tmp_parent/run.stale-$$"
recent_run="$test_tmp_parent/run.recent-$$"
mkdir -p "$stale_run/sealed" "$recent_run"
touch "$stale_run/sealed/file"
chmod 555 "$stale_run/sealed"
touch -t 202001010000 "$stale_run"
rm -f "$test_tmp_parent/.last-sweep"
run_bounded sh -c 'printf "%s" "$TMPDIR" > "$1"; mkdir "$TMPDIR/sealed"; touch "$TMPDIR/sealed/file"; chmod 555 "$TMPDIR/sealed"' \
    sh "$scratch/sealed-tmp" 2>"$scratch/sealed.stderr"
sealed_tmp="$(cat "$scratch/sealed-tmp")"
[ -n "$sealed_tmp" ] && [ ! -e "$sealed_tmp" ] || { echo "read-only fixture survived: $sealed_tmp" >&2; exit 1; }
[ ! -s "$scratch/sealed.stderr" ] || { echo "cleanup was noisy" >&2; cat "$scratch/sealed.stderr" >&2; exit 1; }
# Every wrapper on the host shares the sweep marker, so another test's wrapper
# may have claimed this sweep and still be removing the stale run.
deadline=$(( $(date +%s) + 30 ))
while [ -e "$stale_run" ] && [ "$(date +%s)" -lt "$deadline" ]; do
    sleep 0.05
done
[ ! -e "$stale_run" ] || { echo "stale run survived: $stale_run" >&2; exit 1; }
[ -d "$recent_run" ] || { echo "recent run was removed" >&2; exit 1; }
rmdir "$recent_run"

set +e
HOMEBOY_TEST_TIMEOUT_SECONDS=1 run_bounded sh -c 'printf "%s" "$TMPDIR" > "$1"; trap "" TERM; (trap "" TERM; while :; do sleep 1; done) & pid=$!; printf "%s\t" "$pid" > "$2"; /bin/ps -p "$pid" -o lstart= >> "$2"; while :; do sleep 1; done' sh "$scratch/hung-tmp" "$scratch/descendant-pid" >"$scratch/hung.stdout" 2>"$scratch/hung.stderr"
status=$?
set -e
[ "$status" -eq 124 ]
hung_tmp="$(<"$scratch/hung-tmp")"
[ ! -e "$hung_tmp" ]
IFS="$(printf '\t')" read -r descendant _ < "$scratch/descendant-pid"
if kill -0 "$descendant" 2>/dev/null; then
    echo "TERM-resistant descendant survived runner timeout: $descendant" >&2
    exit 1
fi
if ! perl -0777 -ne 'exit(/test binary .* exceeded suite deadline 1s/ ? 0 : 1)' "$scratch/hung.stderr"; then
    echo "timeout diagnostic did not name the binary and deadline" >&2
    exit 1
fi

run_separate_session_fixture() {
    output_prefix="$1"
    timeout_seconds="$2"
    HOMEBOY_TEST_TIMEOUT_SECONDS="$timeout_seconds" perl -e 'alarm shift @ARGV; exec @ARGV or die "exec: $!\n"' 8 "$runner" sh -c '
        printf "%s" "$TMPDIR" > "$1"
        perl -MPOSIX=setsid -e "setsid() or die qq(setsid: \$!\\n); \$SIG{TERM} = q(IGNORE); \$SIG{INT} = q(IGNORE); open my \$pid, q(>), \$ARGV[0] or die qq(pid: \$!\\n); print \$pid qq(\$\$\\t), qx(/bin/ps -p \$\$ -o lstart=); close \$pid; syswrite STDOUT, qq(ready\\n); while (1) { sleep 1 }" "$2" &
        while :; do sleep 1; done
    ' sh "$scratch/$output_prefix-tmp" "$scratch/$output_prefix-descendant-pid" >"$scratch/$output_prefix.stdout" 2>"$scratch/$output_prefix.stderr" &
    runner_pid=$!
    deadline=$(( $(date +%s) + 5 ))
    # The fixture writes its line after publishing its PID, and the runner
    # forwards it only once its signal handlers are installed.
    while [ ! -s "$scratch/$output_prefix.stdout" ] && [ "$(date +%s)" -lt "$deadline" ]; do
        sleep 0.05
    done
    if [ ! -s "$scratch/$output_prefix.stdout" ]; then
        kill -KILL "$runner_pid" 2>/dev/null || true
        wait "$runner_pid" 2>/dev/null || true
        echo "separate-session fixture did not publish its PID" >&2
        exit 1
    fi
}

assert_separate_session_reaped() {
    output_prefix="$1"
    expected_status="$2"
    set +e
    wait "$runner_pid"
    status=$?
    set -e
    [ "$status" -eq "$expected_status" ]
    tmp="$(<"$scratch/$output_prefix-tmp")"
    [ ! -e "$tmp" ]
    IFS="$(printf '\t')" read -r descendant _ < "$scratch/$output_prefix-descendant-pid"
    if kill -0 "$descendant" 2>/dev/null; then
        echo "separate-session TERM-resistant descendant survived: $descendant" >&2
        exit 1
    fi
}

run_separate_session_fixture timeout 1
assert_separate_session_reaped timeout 124
if ! perl -0777 -ne 'exit(/test binary .* exceeded suite deadline 1s/ ? 0 : 1)' "$scratch/timeout.stderr"; then
    echo "timeout cleanup diagnostic did not name the binary and deadline" >&2
    exit 1
fi

for signal in TERM INT; do
    run_separate_session_fixture "$signal" 30
    kill -"$signal" "$runner_pid"
    assert_separate_session_reaped "$signal" 143
done

set +e
HOMEBOY_TEST_TIMEOUT_SECONDS=0 run_bounded sh -c 'exit 0' >"$scratch/zero.stdout" 2>"$scratch/zero.stderr"
status=$?
set -e
[ "$status" -eq 2 ]
if ! perl -0777 -ne 'exit(/must be a positive integer/ ? 0 : 1)' "$scratch/zero.stderr"; then
    echo "zero timeout was not rejected" >&2
    exit 1
fi

# Stall versus slow (#19693): a binary that keeps printing but completes no
# test is stopped at the stall bound, well inside the backstop; a suite that
# runs past the stall bound while still completing tests, in libtest's pretty,
# quiet (`-q`) or JSON format, finishes and keeps its forwarded output. The
# three formats run side by side, since each has to outlast the bound. Each
# case runs in a subshell: a POSIX shell keeps an assignment prefixed to a
# function call after the call returns.
set +e
started="$(date +%s)"
(HOMEBOY_TEST_STALL_SECONDS=1 HOMEBOY_TEST_TIMEOUT_SECONDS=30 run_bounded sh -c 'echo "running 1 test"; while :; do echo "still working"; sleep 0.2; done') >"$scratch/stall.stdout" 2>"$scratch/stall.stderr"
status=$?
set -e
[ "$status" -eq 124 ]
[ $(( $(date +%s) - started )) -lt 5 ]
if ! perl -0777 -ne 'exit(/test binary .* completed no test for 1s/ ? 0 : 1)' "$scratch/stall.stderr"; then
    echo "stall diagnostic did not name the binary and stall bound" >&2
    exit 1
fi
(HOMEBOY_TEST_STALL_SECONDS=2 HOMEBOY_TEST_TIMEOUT_SECONDS=30 run_bounded sh -c 'for case in 1 2 3 4 5; do sleep 1; echo "test case_$case ... ok"; done') >"$scratch/slow.stdout" &
slow_pid=$!
(HOMEBOY_TEST_STALL_SECONDS=2 HOMEBOY_TEST_TIMEOUT_SECONDS=30 run_bounded sh -c 'echo "running 5 tests"; for mark in . . i F .; do sleep 1; printf "%s" "$mark"; done; echo " 5/5"') >"$scratch/quiet.stdout" &
quiet_pid=$!
(HOMEBOY_TEST_STALL_SECONDS=2 HOMEBOY_TEST_TIMEOUT_SECONDS=30 run_bounded sh -c 'for case in 1 2 3 4 5; do sleep 1; echo "{ \"type\": \"test\", \"name\": \"case_$case\", \"event\": \"ok\" }"; done') >"$scratch/json.stdout" &
json_pid=$!
wait "$slow_pid"
wait "$quiet_pid"
wait "$json_pid"
[ "$(grep -c ' \.\.\. ok$' "$scratch/slow.stdout")" -eq 5 ]
[ "$(tail -n 1 "$scratch/quiet.stdout")" = "..iF. 5/5" ]
[ "$(grep -c '"event": "ok"' "$scratch/json.stdout")" -eq 5 ]
set +e
(HOMEBOY_TEST_STALL_SECONDS=0 HOMEBOY_TEST_TIMEOUT_SECONDS=30 run_bounded sh -c 'exit 0') 2>"$scratch/zero-stall.stderr"
status=$?
set -e
[ "$status" -eq 2 ]
if ! perl -0777 -ne 'exit(/HOMEBOY_TEST_STALL_SECONDS must be a positive integer/ ? 0 : 1)' "$scratch/zero-stall.stderr"; then
    echo "zero stall bound was not rejected" >&2
    exit 1
fi

# A binary that exits while its output waits for a slow reader loses none of it
# (#21063): nextest reads the test list this way, and never runs a missing test.
# The first write fills the pipe, so the exit signal interrupts the second.
lines="$(run_bounded perl -e 'my $line = "x" x 1023 . "\n"; syswrite STDOUT, $line x 64; select undef, undef, undef, 0.3; syswrite STDOUT, $line x 4; select undef, undef, undef, 0.3' | (sleep 1; wc -l))"
[ "$lines" -eq 68 ] || { echo "runner dropped output: $lines of 68 lines" >&2; exit 1; }

# Neither lost output nor a crashed test binary may look like a success.
set +e
run_bounded sh -c 'kill -SEGV $$' 2>"$scratch/crash.stderr"
status=$?
set -e
[ "$status" -eq 139 ] || { echo "crashed test binary exited $status" >&2; exit 1; }
if [ -e /dev/full ]; then
    set +e
    run_bounded echo output >/dev/full 2>"$scratch/full.stderr"
    status=$?
    set -e
    [ "$status" -eq 1 ] || { echo "lost output exited $status" >&2; exit 1; }
fi

# Linux only: the runner is a child subreaper, so orphaned descendants are
# reparented to it. It must reap them while the test binary is still running;
# otherwise they accumulate as zombies for the whole suite and a runner
# process-count guard counts every one of them.
if [ "$(uname -s)" = Linux ]; then
    HOMEBOY_TEST_TIMEOUT_SECONDS=30 "$runner" sh -c 'for i in 1 2 3 4 5 6 7 8 9 10; do sh -c "(sleep 0.1) &"; done; sleep 3; exit 5' &
    runner_pid=$!
    sleep 1.5
    zombies="$(/bin/ps -eo ppid=,stat= | awk -v parent="$runner_pid" '$1 == parent && $2 ~ /Z/' | wc -l)"
    set +e
    wait "$runner_pid"
    status=$?
    set -e
    [ "$status" -eq 5 ]
    if [ "$zombies" -ne 0 ]; then
        echo "runner left $zombies orphaned descendants unreaped during the run" >&2
        exit 1
    fi
fi

# Fixture git must not detach auto maintenance, including for commands whose
# GIT_CONFIG_* layer Homeboy's transport replaces, and the real system config
# stays included.
HOMEBOY_TEST_TIMEOUT_SECONDS=30 GIT_CONFIG_COUNT=0 "$runner" sh -c '
    [ "$(git config --get maintenance.autoDetach)" = false ] &&
    [ "$(git config --get gc.autoDetach)" = false ] &&
    git config --system --list --show-origin >/dev/null
' || { echo "runner did not configure foreground git maintenance" >&2; exit 1; }
