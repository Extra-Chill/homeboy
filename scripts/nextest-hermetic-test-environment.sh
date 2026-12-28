#!/usr/bin/env perl
use strict;
use warnings;
use Cwd qw(abs_path);
use Fcntl qw(F_GETFL F_SETFL O_NONBLOCK O_CREAT O_EXCL O_WRONLY);
use POSIX qw(setsid WNOHANG EINTR EAGAIN EEXIST _exit);
use Time::HiRes qw(time);

sub exec_quietly {
    open STDERR, ">", "/dev/null" or _exit(127);
    exec { $_[0] } @_ or _exit(127);
}

sub run_quietly {
    my $pid = fork();
    return 0 unless defined $pid;
    exec_quietly(@_) if $pid == 0;
    my $reaped;
    do { $reaped = waitpid($pid, 0) } while $reaped == -1 && $! == EINTR;
    return $reaped == $pid && $? == 0;
}

# Actually execute a script: a writable directory can be on a noexec mount,
# where fixture PATH searches would silently skip mock tools (#12345).
# Keep the probe per user so macOS only scans it on first execution, and
# publish it atomically so concurrent tests only execute a complete script.
sub hermetic_exec_probe {
    my ($dir) = @_;
    return 0 unless -d $dir && -w $dir;
    my $probe = "$dir/.homeboy-exec-probe-$>";
    if (!-x $probe) {
        my $staged = "$probe.$$";
        if (sysopen(my $file, $staged, O_WRONLY | O_CREAT | O_EXCL)) {
            my $written = print {$file} "#!/bin/sh\nexit 0\n";
            if (close($file) && $written && chmod((0777 & ~umask()), $staged)) {
                rename $staged, $probe;
            }
            unlink $staged;
        }
    }
    return run_quietly($probe);
}

sub ensure_directory {
    my ($path) = @_;
    return if -d $path;
    # All setup paths are absolute. Create ancestors before their children.
    my ($parent) = $path =~ m{^(.+)/[^/]+\z};
    ensure_directory($parent) if defined $parent;
    return if mkdir($path, 0777) || ($! == EEXIST && -d $path);
    die "cannot create directory $path: $!\n";
}

sub setup_tempdir {
    # Prefer disk-backed scratch over shared tmpfs, and canonical system roots
    # over a caller TMPDIR that the outer invocation may own and clean up.
    my $parent;
    for my $candidate ("/var/tmp", "/tmp", "/dev/shm", $ENV{TMPDIR} // "") {
        next unless length($candidate) && hermetic_exec_probe($candidate);
        $parent = abs_path($candidate) or die "cannot resolve the temp root at $candidate: $!\n";
        last;
    }
    $ENV{HOMEBOY_TEST_TMP_SOURCE} = "system";
    if (!defined $parent) {
        # Last resort only: walking up from a temp workspace in target/ can
        # find the real checkout instead of staying isolated (#12377).
        my ($script_dir) = $0 =~ m{^(.*/)[^/]+\z};
        my $workspace = abs_path(($script_dir // "./") . "..")
            or die "cannot resolve the workspace: $!\n";
        $parent = "$workspace/target/.test-tmp";
        $ENV{HOMEBOY_TEST_TMP_SOURCE} = "in_tree";
    }
    $parent .= "/.homeboy-test-tmp";
    ensure_directory($parent);
    my $tmpdir;
    while (1) {
        $tmpdir = sprintf "%s/run.%06x%06x", $parent, rand(0x1000000), rand(0x1000000);
        # Claim the name atomically; never use another run's directory.
        last if mkdir($tmpdir, 0700);
        die "cannot create directory $tmpdir: $!\n" unless $! == EEXIST;
    }
    # All three spellings must name the same private root.
    @ENV{qw(TMPDIR TMP TEMP)} = ($tmpdir) x 3;
}

sub setup_git_config {
    # Git 2.47+ can detach maintenance, escaping the test group while it is
    # still writing into the fixture. A system-level layer keeps it in the
    # foreground even when Homeboy's transport replaces GIT_CONFIG_* entries.
    my $system_config = "/etc/gitconfig";
    my $pid = open my $git, "-|";
    if (defined $pid) {
        exec_quietly("git", "var", "GIT_CONFIG_SYSTEM") if $pid == 0;
        my $config = do { local $/; <$git> } // "";
        if (close $git) {
            $config =~ s/\n+\z//;
            $system_config = $config;
        }
    }
    $ENV{GIT_CONFIG_SYSTEM} = "$ENV{TMPDIR}/.hermetic-gitconfig";
    open my $layer, ">", $ENV{GIT_CONFIG_SYSTEM} or die "git system config: $!\n";
    print {$layer} "[include]\n\tpath = $system_config\n[maintenance]\n\tautoDetach = false\n[gc]\n\tautoDetach = false\n";
    close $layer or die "git system config: $!\n";
    delete $ENV{GIT_CONFIG_NOSYSTEM};
}

sub setup_environment {
    # Cargo owns the shared compilation target, but fixtures resolve paths and
    # source binaries from their own workspaces.
    delete $ENV{CARGO_TARGET_DIR};
    # Test controls carry through; controller routing, runtime roots, caller
    # identity and all other product context belong to the outer job only.
    delete @ENV{grep { /^HOMEBOY_/ && !/^HOMEBOY_TEST_/ } keys %ENV};
    setup_tempdir();

    # Preserve toolchain locations before replacing the operator's home.
    for my $tool ([CARGO_HOME => ".cargo"], [RUSTUP_HOME => ".rustup"]) {
        my ($name, $relative) = @$tool;
        next if length($ENV{$name} // "");
        $ENV{$name} = ($ENV{HOME} // die "HOME is not set\n") . "/$relative";
    }
    my $home = $ENV{HOME} = "$ENV{TMPDIR}/home";
    my %xdg = (
        XDG_CONFIG_HOME => "$home/.config",
        XDG_DATA_HOME => "$home/.local/share",
        XDG_CACHE_HOME => "$home/.cache",
        XDG_STATE_HOME => "$home/.local/state",
        XDG_RUNTIME_DIR => "$home/run",
    );
    @ENV{keys %xdg} = values %xdg;
    ensure_directory($_) for values %xdg;
    chmod(0700, $home, $xdg{XDG_RUNTIME_DIR}) == 2 or die "private home permissions: $!\n";
    setup_git_config();
}

sub set_nonblocking {
    my ($pipe) = @_;
    my $flags = fcntl($pipe, F_GETFL, 0);
    defined($flags) && fcntl($pipe, F_SETFL, $flags | O_NONBLOCK)
        or die "cannot set nonblocking pipe: $!\n";
}

# Cargo's runner is the last parent guaranteed to receive cancellation. Use
# waitpid(WNOHANG) rather than a shell wait held open by inherited descriptors,
# then reap the test group. Keep the temp root only when debugging with
# HOMEBOY_TEST_KEEP_TMPDIR=1.
#
# Two deadlines bound the binary (#19693): a stall with no libtest completion
# (default 900s) and an absolute backstop (default 3600s). Explicitly allowing
# unbounded execution disables both.
sub run_test {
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
    set_nonblocking($output);
    my $remove_tree = sub {
        my ($tree) = @_;
        run_quietly("rm", "-rf", "--", $tree);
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
    set_nonblocking($_) for $wake, $waker;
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
}

eval { setup_environment(); 1 } or do {
    print STDERR "hermetic test environment: $@";
    exit 1;
};
run_test();
