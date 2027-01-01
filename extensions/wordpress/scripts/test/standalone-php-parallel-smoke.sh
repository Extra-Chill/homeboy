#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ "$(uname -s)" != Linux ]; then
    echo 'SKIP: standalone PHP parallel smoke requires Linux cgroups'
    exit 0
fi
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
HOMEBOY_EXTENSION_PATH="$(cd "$script_dir/../.." && pwd)"
export HOMEBOY_EXTENSION_PATH
export HOMEBOY_COMPONENT_PATH="$work/component" HOMEBOY_COMPONENT_ID=component HOMEBOY_COMPONENT_SHAPE=plugin
export HOMEBOY_SETTINGS_JSON='{}' HOMEBOY_CACHE_DIR="$work/cache" TMPDIR="$work/cache"
export HOMEBOY_PHP_BIN=php HOMEBOY_NODE_BIN=node
export HOMEBOY_RUNTIME_WP_CODEBOX_PATHS="$work/codebox.sh" HOMEBOY_RUNTIME_SIDECAR_WRITER="$work/writer.sh"
mkdir -p "$HOMEBOY_COMPONENT_PATH/tests" "$HOMEBOY_CACHE_DIR"

# Supply an inherited CPU quota without depending on the host's grant.
cat > "$work/resources.cjs" <<'JS'
const os = require('node:os');
const fs = require('node:fs/promises');
const { syncBuiltinESMExports } = require('node:module');
const readFile = fs.readFile;
os.availableParallelism = () => 8;
fs.readFile = async (file, ...args) => {
  if (file === '/proc/self/cgroup') return '0::/service/job\n';
  if (file === '/sys/fs/cgroup/service/cpu.max') return `${Number(process.env.FIXTURE_CPUS) * 100000} 100000\n`;
  if (String(file).startsWith('/sys/fs/cgroup/')) return 'max 100000\n';
  return readFile(file, ...args);
};
syncBuiltinESMExports();
JS
export NODE_OPTIONS="--require=$work/resources.cjs"
cat > "$work/codebox.sh" <<'SH'
homeboy_wp_codebox_wordpress_source() {
    HOMEBOY_WP_CODEBOX_WORDPRESS_SOURCE_ROOT="$HOMEBOY_COMPONENT_PATH"
}
SH
cat > "$work/writer.sh" <<'SH'
homeboy_sidecar_emit() {
    [ "$1" = test.failure ] || return 1
    printf '%s\n' "$2" >> "$HOMEBOY_TEST_FAILURES_FILE"
}
SH
cat > "$work/smoke.php" <<'PHP'
<?php
$name = basename($argv[0], '-smoke.php');
$dir = getenv('FIXTURE_CASE');
$mode = getenv('FIXTURE_MODE');
function awaitFile($path) {
    $deadline = microtime(true) + 8;
    while (!is_file($path)) {
        if (microtime(true) > $deadline) {
            touch($path . '.timed-out');
            fwrite(STDERR, "FAIL: fixture rendezvous timed out\n");
            exit(97);
        }
        usleep(10000);
    }
}
file_put_contents("$dir/$name.attempts", "attempt\n", FILE_APPEND);
file_put_contents("$dir/$name.pid", getmypid());
if ($mode === 'interrupt') {
    awaitFile("$dir/never");
}
if ($mode === 'parallel') {
    if ($name === 'a') {
        // With two slots, e can only start after b, c and d have finished.
        awaitFile("$dir/e.ready");
    } elseif ($name === 'b' && !is_file("$dir/b.overlap")) {
        awaitFile("$dir/a.pid");
        touch("$dir/b.overlap");
        fwrite(STDERR, "FAIL: only on parallel attempt\n");
        exit(19);
    } elseif ($name === 'e') {
        touch("$dir/e.ready");
        awaitFile("$dir/e.release");
    }
    if (($name === 'b' || $name === 'c') && count(file("$dir/$name.attempts")) > 1 && !is_file("$dir/e.done")) {
        fwrite(STDERR, "FAIL: confirmation overlapped the pool\n");
        exit(96);
    }
}
if ($mode === 'serial') {
    if (($name === 'a' && is_file("$dir/b.pid")) || ($name === 'b' && !is_file("$dir/a.done"))) {
        exit(98);
    }
    touch("$dir/$name.done");
}
echo "out $name first\nout $name last";
fwrite(STDERR, "err $name first\nerr $name last");
if ($name === 'c') {
    echo "\nFAIL: real failure\n";
    exit(23);
}
if ($name === 'e') {
    touch("$dir/e.done");
}
PHP
for name in a b c d e; do
    cp "$work/smoke.php" "$HOMEBOY_COMPONENT_PATH/tests/$name-smoke.php"
done

python3 - "$work" "$script_dir/test-runner.sh" <<'PY'
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

work, runner = Path(sys.argv[1]), sys.argv[2]


def check(mode, cpus):
    case = work / mode
    case.mkdir()
    records = case / 'failures.jsonl'
    env = dict(os.environ, FIXTURE_MODE=mode, FIXTURE_CASE=str(case), FIXTURE_CPUS=str(cpus),
               HOMEBOY_TEST_FAILURES_FILE=str(records))
    with (case / 'stdout').open('w') as out, (case / 'stderr').open('w') as err:
        with subprocess.Popen(['bash', runner], env=env, stdout=out, stderr=err) as proc:
            try:
                if mode == 'interrupt':
                    deadline = time.monotonic() + 6
                    while not all((case / f'{name}.pid').exists() and (case / f'{name}.pid').stat().st_size
                                  for name in 'ab'):
                        assert proc.poll() is None and time.monotonic() < deadline, 'two live smokes not observed'
                        time.sleep(.02)
                    proc.terminate()
                elif mode == 'parallel':
                    # e cannot finish until the runner prints a's complete result.
                    deadline = time.monotonic() + 10
                    while 'PHP_SMOKE_OK:tests/a-smoke.php\n' not in (case / 'stdout').read_text():
                        assert proc.poll() is None and time.monotonic() < deadline, (
                            'rolling pool did not complete and print a while e was still running',
                            (case / 'stdout').read_text(), (case / 'stderr').read_text())
                        time.sleep(.02)
                    assert (case / 'e.ready').exists() and not (case / 'e.done').exists()
                    (case / 'e.release').touch()
                status = proc.wait(timeout=12)
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=12)
    stdout = (case / 'stdout').read_text()
    stderr = (case / 'stderr').read_text()
    assert not list((work / 'cache').iterdir()), 'runner left temporary captures'
    if mode == 'interrupt':
        assert status == 143, (status, stdout, stderr)
        assert not (case / 'never.timed-out').exists(), 'smokes exited on their own instead of being interrupted'
        assert sorted(path.stem for path in case.glob('*.pid')) == ['a', 'b'], 'runner exceeded its two-CPU quota'
        for name in 'ab':
            pid = int((case / f'{name}.pid').read_text())
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                continue
            raise AssertionError(f'Smoke {name} survived interruption (pid {pid})')
        return

    assert status == 23, (status, stdout, stderr)
    expected = []
    for name in 'abcde':
        path = f'tests/{name}-smoke.php'
        expected.append(f'PHP_SMOKE_BEGIN:{path}')
        if name == 'b' and mode == 'parallel':
            expected.append(f'PHP_SMOKE_PARALLEL_ONLY_FAILURE:{path}')
        expected.extend([f'out {name} first', f'out {name} last'])
        if name == 'c':
            expected.extend(['FAIL: real failure', f'PHP_SMOKE_CAUSE:{path}:FAIL: real failure',
                             f'PHP_SMOKE_FAIL:{path}:exit=23'])
        else:
            expected.append(f'PHP_SMOKE_OK:{path}')
    expected.append('PHP_SMOKE_SUMMARY:passed=4 failed=1')
    assert stdout[stdout.index('PHP_SMOKE_BEGIN:'):].splitlines()[:len(expected)] == expected, stdout
    assert [line for line in stderr.splitlines() if line.startswith('err ')] == [
        f'err {name} {part}' for name in 'abcde' for part in ('first', 'last')], stderr
    assert 'only on parallel attempt' not in stderr + stdout
    assert 'err a first' not in stdout and 'out a first' not in stderr
    failures = [json.loads(line) for line in records.read_text().splitlines()]
    assert [record['test_id'] for record in failures] == ['tests/c-smoke.php'], failures
    assert 'exited 23: FAIL: real failure' in failures[0]['message'], failures
    for name in 'abcde':
        attempts = (case / f'{name}.attempts').read_text().splitlines()
        assert len(attempts) == (2 if mode == 'parallel' and name in 'bc' else 1), (name, attempts)
    assert (case / 'b.overlap').exists() == (mode == 'parallel')


check('parallel', 2)
check('serial', 1)
check('interrupt', 2)
print('Standalone PHP parallel smoke passed')
PY
