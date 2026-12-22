#!/bin/sh
set -eu

# Cargo owns the shared target for compilation. Test binaries must not inherit
# that production routing because several hermetic fixtures resolve source
# binaries and paths from their own isolated workspace.
unset CARGO_TARGET_DIR

# CI itself runs through Homeboy and exports its runtime root. The test harness
# owns its runtime root, so inheriting the controller's makes fixture state land
# outside each test's isolated home.
unset HOMEBOY_RUNTIME_TMPDIR

# The outer runner job owns its snapshot, placement, and caller identity. Each
# test owns an independent controller/runner fixture; inheriting the outer job
# makes fixture harvest validate unrelated transport metadata and changes CLI
# routing before the test can establish its own context.
unset HOMEBOY_SOURCE_SNAPSHOT_JSON HOMEBOY_LAB_OFFLOAD_JSON
unset HOMEBOY_RUNNER_HOSTED_EXEC HOMEBOY_RUNNER_PLACEMENT_RESOLVED
unset HOMEBOY_RUNNER_ID HOMEBOY_LAB_RUNNER_ID HOMEBOY_LAB_EXECUTION_RUNNER_ID
unset HOMEBOY_RUNNER_JOB_ID HOMEBOY_RUNNER_CHILD_RESERVATION
unset HOMEBOY_RUNNER_JOB_EXECUTION_CONTEXT_ID
unset HOMEBOY_CALLER_CONTEXT

# Give the test a PRIVATE temp root rather than unsetting TMPDIR (#12345).
#
# Unsetting it did not isolate anything. It handed every test the shared system
# `/tmp` -- the least isolated directory on the machine -- and silently assumed
# that directory is executable.
#
# On a host that mounts /tmp noexec, a fixture that writes a mock executable
# into its temp dir cannot run it, and the failure mode is not an error. Bash's
# PATH search calls access(X_OK); Linux fails that on a noexec mount, so bash
# SKIPS the mock and invokes the real binary further down PATH. The test does
# not report a missing mock -- it quietly talks to the real tool and asserts
# against whatever that returns. `tests/release_asset_completeness_test.rs`
# failed all 7 of its cases that way, reporting a GitHub release lookup error
# for a tag that never existed.
#
# The root is a system temp directory that is PROVEN executable, chosen by
# actually running a script from it rather than assuming.
#
# It must live outside the repository. `target/` is tempting -- cargo runs test
# binaries from there, so it is exec-capable by construction -- but a temp
# workspace nested inside a git checkout is not equivalent to one in /tmp: code
# that walks up looking for a repository root escapes the temp directory and
# finds the real one. That regressed
# `from_spec_dispatch_defaults_replace_stale_cwd_in_snapshot_workspace`, which
# resolved its isolated workspace to the homeboy checkout itself. `target/` is
# kept only as a last resort, for a host where no system temp directory can
# execute anything at all.
#
# The probe executable is persistent per user and reused, not rewritten per
# run: macOS scans every newly written executable on its first exec (~100ms),
# which every test process would otherwise pay. It is published atomically, so
# a concurrent run only ever executes a complete probe.
hermetic_exec_probe() {
    probe_dir="$1"
    [ -d "$probe_dir" ] && [ -w "$probe_dir" ] || return 1
    probe="${probe_dir}/.homeboy-exec-probe-$(id -u)"
    if [ ! -x "$probe" ]; then
        staged="${probe}.$$"
        printf '#!/bin/sh\nexit 0\n' > "$staged" 2>/dev/null &&
            chmod +x "$staged" 2>/dev/null &&
            mv -f "$staged" "$probe" 2>/dev/null
        rm -f "$staged"
    fi
    "$probe" 2>/dev/null
}

hermetic_workspace_root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
hermetic_tmp_parent=""
# The outer Homeboy invocation exports its own durable TMPDIR. Nesting test
# roots there makes short-path aliases resolve to a different physical path and
# lets invocation cleanup own the parent of live test state. Prefer canonical
# system roots; retain an unrelated caller TMPDIR as a portable fallback.
# Prefer disk-backed scratch: /tmp and /dev/shm can be small, shared tmpfs
# volumes. Build/deploy fixtures exercise real capacity admission and must not
# compete with the host's RAM-backed scratch for their filesystem reserve.
for hermetic_candidate in /var/tmp /tmp /dev/shm "${TMPDIR:-}"; do
    [ -n "$hermetic_candidate" ] || continue
    if hermetic_exec_probe "$hermetic_candidate"; then
        hermetic_tmp_parent="$(CDPATH= cd -- "$hermetic_candidate" && pwd -P)"
        break
    fi
done
hermetic_tmp_source=system
if [ -z "$hermetic_tmp_parent" ]; then
    # Nothing on this host can execute from a system temp directory. Fall back
    # into the tree, which cargo has already proven executable, and accept that
    # repository-root walks will see the checkout.
    hermetic_tmp_parent="${hermetic_workspace_root}/target/.test-tmp"
    hermetic_tmp_source=in_tree
fi
# Which root was chosen, so a test can assert the preference held rather than
# hard-coding a location that is only correct on some hosts.
HOMEBOY_TEST_TMP_SOURCE="$hermetic_tmp_source"
export HOMEBOY_TEST_TMP_SOURCE
hermetic_tmp_parent="${hermetic_tmp_parent}/.homeboy-test-tmp"
if ! mkdir -p "$hermetic_tmp_parent"; then
    echo "hermetic test environment: cannot create the temp root at $hermetic_tmp_parent" >&2
    exit 1
fi
TMPDIR="$(mktemp -d "$hermetic_tmp_parent/run.XXXXXX")"
export TMPDIR
# All three spellings must name the same root. Code reading TMP or TEMP must not
# land somewhere else than code reading TMPDIR.
TMP="$TMPDIR"
TEMP="$TMPDIR"
export TMP TEMP

# Isolate the entire test binary, including tests which only read defaults and
# never construct a HomeGuard. Preserve toolchain locations before replacing
# HOME so fixture commands can still find the installed Rust toolchain.
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export CARGO_HOME RUSTUP_HOME
# Only test-runner controls belong to the outer invocation. Tests may explicitly
# inject any product context after startup; none comes from the operator job.
for hermetic_name in $(env | cut -d= -f1 | grep '^HOMEBOY_' || true); do
    case "$hermetic_name" in
        HOMEBOY_TEST_*) ;;
        *) unset "$hermetic_name" ;;
    esac
done
HOME="$TMPDIR/home"
XDG_CONFIG_HOME="$HOME/.config"
XDG_DATA_HOME="$HOME/.local/share"
XDG_CACHE_HOME="$HOME/.cache"
XDG_STATE_HOME="$HOME/.local/state"
XDG_RUNTIME_DIR="$HOME/run"
export HOME XDG_CONFIG_HOME XDG_DATA_HOME XDG_CACHE_HOME XDG_STATE_HOME XDG_RUNTIME_DIR
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$HOME" "$XDG_RUNTIME_DIR"

# Git 2.47+ runs auto maintenance detached after fetch, commit and similar
# commands. That background git escapes the fixture's process group, outlives
# the fixture, and keeps writing into temp repositories the test is removing.
# Keep fixture git in the foreground through a system-level config layer that
# includes the real one. Unlike GIT_CONFIG_* entries, which Homeboy's git
# transport deliberately replaces for remote commands, this layer reaches every
# git the test spawns.
hermetic_git_system_config="$(git var GIT_CONFIG_SYSTEM 2>/dev/null || printf '%s' /etc/gitconfig)"
GIT_CONFIG_SYSTEM="$TMPDIR/.hermetic-gitconfig"
printf '[include]\n\tpath = %s\n[maintenance]\n\tautoDetach = false\n[gc]\n\tautoDetach = false\n' \
    "$hermetic_git_system_config" > "$GIT_CONFIG_SYSTEM"
export GIT_CONFIG_SYSTEM
# Runner transport may disable system config. Our private system layer is
# intentional and must reach fixture git, including transport-replaced envs.
unset GIT_CONFIG_NOSYSTEM
unset hermetic_git_system_config

# Cargo's runner is the last parent guaranteed to receive cancellation when a
# test binary is interrupted. A Perl parent uses waitpid(WNOHANG), rather than
# a shell `wait` held open by inherited descriptors, then reaps the test group.
# Homeboy test daemons deliberately stay in this group instead of daemonizing.
#
# It also owns the temp root above: this script `exec`s into it, so an EXIT trap
# here would never fire, and an accumulating per-test directory under `target/`
# would be a disk leak. Set HOMEBOY_TEST_KEEP_TMPDIR=1 to retain it for
# debugging.
#
# Two deadlines bound the binary (#19693). A slow suite on a loaded host is not
# a hung one, so the tight bound is a stall: no test completed (no libtest
# result on stdout, in its pretty, quiet or JSON format) for HOMEBOY_TEST_STALL_SECONDS
# (default 900). HOMEBOY_TEST_TIMEOUT_SECONDS (default 3600) is the generous
# absolute backstop. HOMEBOY_TEST_ALLOW_UNBOUNDED=1 with
# HOMEBOY_TEST_TIMEOUT_SECONDS=unbounded disables both.
exec perl -MPOSIX=setsid,WNOHANG,EINTR,EAGAIN -MTime::HiRes=time -MIO::Handle -e '
    my $timeout_value = $ENV{HOMEBOY_TEST_TIMEOUT_SECONDS};
    my $unbounded = defined($timeout_value) && $timeout_value eq "unbounded"
        && ($ENV{HOMEBOY_TEST_ALLOW_UNBOUNDED} // "") eq "1";
    if (!$unbounded && defined($timeout_value) && $timeout_value !~ /^[1-9][0-9]*$/) {
        print STDERR "hermetic test environment: HOMEBOY_TEST_TIMEOUT_SECONDS must be a positive integer; unbounded execution requires HOMEBOY_TEST_ALLOW_UNBOUNDED=1 and HOMEBOY_TEST_TIMEOUT_SECONDS=unbounded\n";
        exit 2;
    }
    my $stall_value = $ENV{HOMEBOY_TEST_STALL_SECONDS};
    if (defined($stall_value) && $stall_value !~ /^[1-9][0-9]*$/) {
        print STDERR "hermetic test environment: HOMEBOY_TEST_STALL_SECONDS must be a positive integer\n";
        exit 2;
    }
    my $timeout_seconds = $unbounded ? undef : (defined($timeout_value) ? $timeout_value : 3600);
    my $stall_seconds = $unbounded ? undef : (defined($stall_value) ? $stall_value : 900);
    # Adopt descendants of a completed test group long enough to reap them.
    # CI containers commonly run a PID 1 that does not reap orphaned children.
    syscall(157, 36, 1, 0, 0, 0) if $^O eq "linux";
    # The binary writes stdout through this process, which forwards it and
    # reads test completions from it for the stall bound.
    pipe(my $output, my $output_writer) or die "pipe: $!\n";
    my $child = fork();
    die "fork: $!\n" unless defined $child;
    if ($child == 0) {
        setsid() or die "setsid: $!\n";
        open(STDOUT, ">&", $output_writer) or die "stdout: $!\n";
        exec @ARGV or die "exec: $!\n";
    }
    close $output_writer;
    $output->blocking(0);
    my $remove_tree = sub {
        my ($tree) = @_;
        system("sh", "-c", "rm -rf -- \"\$1\" 2>/dev/null", "sh", $tree);
        return unless -e $tree;
        # Fixtures seal some directories read-only, and rm cannot empty those.
        system("find", $tree, "-type", "d", "!", "-perm", "-u+rwx", "-exec", "chmod", "u+rwx", "{}", ";");
        system("rm", "-rf", "--", $tree);
    };
    my $discard_tmpdir = sub {
        return if $ENV{HOMEBOY_TEST_KEEP_TMPDIR};
        my $tmpdir = $ENV{TMPDIR};
        # Only ever remove the directory this script created.
        return unless defined $tmpdir && $tmpdir =~ m{/\.homeboy-test-tmp/run\.[^/]+$};
        $remove_tree->($tmpdir);
    };
    # A SIGKILLed run never discards its directory, so later runs remove what it
    # left. Two days is far past the default one-hour deadline. The marker keeps
    # this to one scan an hour, since nextest starts a process per test.
    my $sweep_stale_runs = sub {
        return if $ENV{HOMEBOY_TEST_KEEP_TMPDIR};
        return unless ($ENV{TMPDIR} // "") =~ m{^(.*/\.homeboy-test-tmp)/run\.[^/]+$};
        my $parent = $1;
        my $marker = "$parent/.last-sweep";
        my $swept = (stat $marker)[9];
        return if defined $swept && time - $swept < 3600;
        open(my $touch, ">", $marker) or return;
        close $touch;
        utime undef, undef, $marker;
        opendir(my $entries, $parent) or return;
        for my $entry (grep { /^run\.[^\/]+$/ } readdir $entries) {
            my $path = "$parent/$entry";
            my ($owner, $modified) = (lstat $path)[4, 9];
            next unless defined $modified && -d _ && $owner == $>;
            $remove_tree->($path) if time - $modified > 2 * 86400;
        }
        closedir $entries;
    };
    my $process_snapshot = sub {
        open my $ps, "-|", "/bin/ps", "-axo", "pid=,ppid=,lstart=" or return {};
        my %processes;
        while (my $line = <$ps>) {
            my ($pid, $parent, $started) = $line =~ /^\s*(\d+)\s+(\d+)\s+(.+?)\s*$/;
            $processes{$pid} = { pid => $pid, parent => $parent, started => $started }
                if defined $pid;
        }
        close $ps;
        return \%processes;
    };
    my $descendants = sub {
        my ($root, $processes) = @_;
        my %children;
        for my $process (values %$processes) {
            push @{ $children{$process->{parent}} }, $process;
        }
        my @tree = grep { defined } ($processes->{$root});
        my %seen = ($root => 1);
        for (my $index = 0; $index < @tree; $index++) {
            for my $process (@{ $children{$tree[$index]{pid}} // [] }) {
                next if $seen{$process->{pid}}++;
                push @tree, $process;
            }
        }
        return @tree;
    };
    my $signal_owned = sub {
        my ($signal, $owned) = @_;
        # A nested Homeboy command can make its own process group. Snapshot the
        # tree before signaling the test group so those descendants cannot
        # reparent and escape cleanup when the test binary exits.
        my $current = $process_snapshot->();
        for my $pid (keys %$owned) {
            next unless exists $current->{$pid} && $current->{$pid}{started} eq $owned->{$pid};
            kill $signal, $pid;
        }
        kill $signal, -$child;
    };
    my $cleanup = sub {
        # A clean test leaves no process in its private group. Avoid both the
        # process-table scan and termination grace period for normal nextest
        # cases.
        return unless kill 0, -$child;
        my $snapshot = $process_snapshot->();
        my %owned = map { $_->{pid} => $_->{started} } $descendants->($child, $snapshot);
        $signal_owned->("TERM", \%owned);
        # Re-discover after the grace period so descendants started while the
        # first snapshot was taken receive the forced signal too. Retain the
        # TERM snapshot: a cooperative parent can exit and reparent a detached
        # TERM-resistant child before escalation.
        select undef, undef, undef, 1;
        $snapshot = $process_snapshot->();
        $owned{$_->{pid}} = $_->{started} for $descendants->($child, $snapshot);
        $signal_owned->("KILL", \%owned);
        waitpid $child, 0;
        # SIGKILL is asynchronous. A single WNOHANG poll can run before an
        # adopted descendant exits, leaving its zombie visible after cleanup.
        # Keep reaping within a bounded grace period before releasing test state.
        my $reap_deadline = time + 1;
        while (1) {
            my $reaped = waitpid(-1, WNOHANG);
            next if $reaped > 0;
            last if $reaped < 0 || time >= $reap_deadline;
            select undef, undef, undef, 0.01;
        }
    };
    $SIG{HUP} = $SIG{INT} = $SIG{TERM} = sub {
        $cleanup->();
        # Only after the process group is gone: a surviving descendant could
        # still be writing into the temp root.
        $discard_tmpdir->();
        exit 143;
    };
    # Block on the child instead of polling: on macOS a short poll sleep is
    # coalesced to ~100ms or more, which every test process would pay. Child
    # exits wake the wait through a self-pipe. Perl defers signal handlers to
    # op boundaries, so a SIGCHLD landing just before select enters the kernel
    # runs only after select returns; each wait is therefore capped at one
    # second, which bounds that rare missed wake instead of leaving it to the
    # stall bound. The backstop is an alarm.
    my $binary = $ARGV[0] // "test binary";
    if (defined $timeout_seconds) {
        $SIG{ALRM} = sub {
            print STDERR "hermetic test environment: test binary $binary exceeded suite deadline ${timeout_seconds}s; terminating its process group\n";
            $cleanup->();
            $discard_tmpdir->();
            exit 124;
        };
        alarm $timeout_seconds;
    }
    pipe(my $wake, my $waker) or die "pipe: $!\n";
    $_->blocking(0) for $wake, $waker;
    $SIG{CHLD} = sub { syswrite $waker, "x" };
    # A reader that goes away is a failed write below, which cleans up first.
    $SIG{PIPE} = "IGNORE";
    # A test completed when libtest reports a result: a pretty `... ok`
    # line, a JSON test event, or under `-q` a `.`, `F` or `i` mark that
    # extends a line made only of marks (with its ` N/M` count). The current
    # line is carried across reads so a result split between them counts.
    my $result = qr/\.\.\. (?:ok|FAILED|ignored)\b|"type": ?"test",.*"event": ?"(?:ok|failed|ignored)"/;
    my $quiet = qr/^[.Fi]+(?: \d+\/\d+)?$/;
    my ($last_completion, $line) = (time, "");
    # Forward available output: 1 when some was forwarded, 0 at end of
    # output, undef when none is available yet.
    my $forward = sub {
        my ($read, $chunk);
        do { $read = sysread($output, $chunk, 65536) } until defined $read || $! != EINTR;
        return $read unless $read;
        for (my $offset = 0; $offset < $read;) {
            my $written = syswrite(STDOUT, $chunk, $read - $offset, $offset);
            if (defined $written) { $offset += $written; next; }
            # SIGCHLD interrupts a write that is waiting for a slow reader.
            next if $! == EINTR;
            if ($! == EAGAIN) {
                vec(my $writable = "", fileno(STDOUT), 1) = 1;
                select undef, $writable, undef, 1;
                next;
            }
            # Lost output can hide tests from nextest, so it is never a success.
            print STDERR "hermetic test environment: cannot forward output of test binary $binary: $!\n";
            $cleanup->();
            $discard_tmpdir->();
            exit 1;
        }
        my @parts = split /\n/, $chunk, -1;
        for my $index (0 .. $#parts) {
            my $current = $line . $parts[$index];
            $last_completion = time
                if ($current =~ $result && $line !~ $result)
                || ($parts[$index] =~ /[.Fi]/ && $current =~ $quiet);
            $line = $index < $#parts ? "" : substr($current, -4096);
        }
        return 1;
    };
    my ($exit, $output_open) = (undef, 1);
    # As a Linux subreaper this process inherits every orphaned descendant of
    # the test binary (for example a git child whose spawning wrapper exited).
    # Reap any child while waiting so those orphans cannot accumulate as
    # zombies for the whole suite; a resource guard counts them as processes.
    WAIT: while (1) {
        while (1) {
            my $reaped = waitpid -1, WNOHANG;
            last if $reaped == 0;
            if ($reaped == $child || $reaped < 0) { $exit = $?; last WAIT; }
        }
        my $remaining;
        if (defined $stall_seconds) {
            $remaining = $last_completion + $stall_seconds - time;
            if ($remaining <= 0) {
                print STDERR "hermetic test environment: test binary $binary completed no test for ${stall_seconds}s; terminating its process group\n";
                $cleanup->();
                $discard_tmpdir->();
                exit 124;
            }
        }
        $remaining = 1 if !defined $remaining || $remaining > 1;
        my $watched = "";
        vec($watched, fileno($wake), 1) = 1;
        vec($watched, fileno($output), 1) = 1 if $output_open;
        next unless select(my $ready = $watched, undef, undef, $remaining) > 0;
        sysread($wake, my $drained, 4096) if vec($ready, fileno($wake), 1);
        if ($output_open && vec($ready, fileno($output), 1)) {
            my $forwarded = $forward->();
            $output_open = 0 if defined $forwarded && !$forwarded;
        }
    }
    alarm 0;
    1 while $output_open && $forward->();
    $cleanup->();
    $discard_tmpdir->();
    $sweep_stale_runs->();
    # A crash leaves the exit code bits at zero; report it as a shell would.
    if (my $signal = $exit & 127) {
        print STDERR "hermetic test environment: test binary $binary was killed by signal $signal\n";
        exit(128 + $signal);
    }
    exit($exit >> 8);
' -- "$@"
