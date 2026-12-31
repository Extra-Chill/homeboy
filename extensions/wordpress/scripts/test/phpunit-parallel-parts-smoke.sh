#!/usr/bin/env bash
set -euo pipefail

if [ "$(uname -s)" != Linux ]; then
    printf 'SKIP: PHPUnit parallel parts smoke requires Linux cgroups\n'
    exit 0
fi

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd "$script_dir/../../../.." && pwd)
export HOMEBOY_RUNTIME_WRITE_TEST_RESULTS="$repo_root/crates/homeboy-core/src/extension/runtime/write-test-results.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export FIXTURE="$work" HOMEBOY_COMPONENT_PATH="$work/data-machine" HOMEBOY_COMPONENT_ID=data-machine
export HOMEBOY_LAB_GATE_CPU_WEIGHT=1 HOMEBOY_TEST_DISCOVERY_CACHE_DIR="$work/cache"
export HOMEBOY_WP_CODEBOX_COMMAND_JSON
HOMEBOY_WP_CODEBOX_COMMAND_JSON=$(jq -cn --arg stub "$work/codebox.cjs" '["node", $stub]')
settings='{"database_type":"sqlite","phpunit_no_tests":"fail","wp_codebox_phpunit_bootstrap_mode":"managed","wp_codebox_phpunit_config":"/wordpress/wp-content/plugins/data-machine/phpunit.sqlite.xml.dist"}'
mkdir -p "$HOMEBOY_COMPONENT_PATH/tests" "$work/cache"
config="$HOMEBOY_COMPONENT_PATH/phpunit.sqlite.xml.dist"
printf '<?php // Plugin Name: Data Machine fixture\n' > "$HOMEBOY_COMPONENT_PATH/data-machine.php"
{
    printf '<phpunit><testsuites><testsuite name="SQLite"><directory suffix="Test.php">tests</directory>\n'
    for n in $(seq 1 23); do
        printf '<exclude>tests/Excluded%sTest.php</exclude>\n' "$n"
        touch "$HOMEBOY_COMPONENT_PATH/tests/Excluded${n}Test.php"
    done
    printf '</testsuite></testsuites></phpunit>\n'
} > "$config"
for n in $(seq -w 1 32); do
    printf '<?php class Case%sTest {}\n' "$n" > "$HOMEBOY_COMPONENT_PATH/tests/Case${n}Test.php"
done

# Exercise the job resource reader independently of the controller's grant.
cat > "$work/job-resources.cjs" <<'NODE'
const os = require('node:os');
const fs = require('node:fs/promises');
const { syncBuiltinESMExports } = require('node:module');
const readFile = fs.readFile;
const kernelFiles = new Map([
  ['/proc/meminfo', 'MemAvailable: 8388608 kB\n'],
  ['/proc/self/cgroup', '0::/service/job\n'],
  ['/sys/fs/cgroup/service/job/cpu.max', 'max 100000\n'],
  ['/sys/fs/cgroup/service/cpu.max', `${process.env.FIXTURE_CPU_QUOTA || 400000} 100000\n`],
  ['/sys/fs/cgroup/service/memory.max', `${process.env.FIXTURE_MEMORY_LIMIT || 8589934592}\n`],
  ['/sys/fs/cgroup/service/memory.current', '1073741824\n'],
]);
os.availableParallelism = () => Number(process.env.FIXTURE_ALLOWED_CPUS || 8);
fs.readFile = async (file, ...args) => {
  if (kernelFiles.has(file)) return kernelFiles.get(file);
  if (String(file).startsWith('/sys/fs/cgroup/')) throw Object.assign(new Error('Missing fixture controller'), { code: 'ENOENT' });
  return readFile(file, ...args);
};
syncBuiltinESMExports();
NODE

cat > "$work/codebox.cjs" <<'NODE'
const fs = require('node:fs');
const path = require('node:path');
const args = process.argv.slice(2);
const arg = (name) => args[args.indexOf(name) + 1];
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
async function main() {
  if (args[0] === '--version') { console.log('0.64.1'); return; }
  if (args.join(' ') === 'runtime descriptor --json') {
    console.log(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } }));
    return;
  }
  if (args[0] === 'recipe') { fs.copyFileSync(arg('--options'), arg('--output')); return; }
  const options = JSON.parse(fs.readFileSync(arg('--recipe')));
  const plugin = process.env.HOMEBOY_COMPONENT_PATH;
  const xml = fs.readFileSync(path.join(plugin, path.basename(options.phpunitXml)), 'utf8');
  const excludes = [...xml.matchAll(/<exclude>(.*?)<\/exclude>/g)].map((match) => match[1]);
  const files = fs.readdirSync(path.join(plugin, 'tests')).filter((file) => !excludes.includes(`tests/${file}`))
    .map((file) => `/wordpress/wp-content/plugins/data-machine/tests/${file}`);
  const result = (stdout, exitCode) => console.log(JSON.stringify({ success: exitCode === 0, executions: [{ command: 'wordpress.phpunit', exitCode, stdout }] }));
  if (options.discoveryOnly) {
    result(JSON.stringify({ schema: 'wp-codebox/phpunit-discovery/v1', plugin_slug: 'data-machine', files }), 0);
    return;
  }
  const selected = options.changedTestFiles || (options.selectedTestFile ? files.filter((file) => file.endsWith(options.selectedTestFile)) : files);
  const run = process.env.CASE_ARTIFACTS;
  const mode = process.env.CASE_MODE;
  const root = arg('--artifacts');
  const name = path.basename(root);
  const live = path.join(run, `${name}.live`);
  fs.writeFileSync(live, String(process.pid));
  fs.writeFileSync(path.join(run, `${name}.files`), JSON.stringify(selected));
  process.on('SIGTERM', () => { fs.unlinkSync(live); process.exit(143); });
  if (mode !== 'serial') {
    const deadline = Date.now() + 10000;
    while (!fs.existsSync(path.join(run, 'overlap'))) {
      if (fs.readdirSync(run).filter((file) => file.endsWith('.live')).length > 1) fs.closeSync(fs.openSync(path.join(run, 'overlap'), 'a'));
      if (Date.now() > deadline) throw Error('parts did not overlap');
      await wait(20);
    }
  }
  if (mode === 'cancel' || (mode === 'timeout' && name === 'part-1')) await wait(20000);
  fs.unlinkSync(live);
  if (mode === 'crash' && name === 'part-1') process.kill(process.pid, 'SIGKILL');
  const failed = mode === 'failure' && selected.some((file) => file.endsWith('/Case01Test.php')) ? 1 : 0;
  const total = selected.length;
  const runtime = 'runtime-fixture';
  fs.mkdirSync(path.join(root, runtime, 'files', 'phpunit'), { recursive: true });
  if (options.changedTestFiles) {
    const matched = mode === 'mismatch' && name === 'part-1' ? total - 1 : total;
    fs.writeFileSync(path.join(root, runtime, 'files', 'phpunit', '.pg-test-result.txt'), `SCOPED_TEST_FILES requested=${total} matched=${matched}\n`);
  }
  fs.writeFileSync(path.join(root, 'latest-runtime.json'), JSON.stringify({ paths: { runtimeDirectory: runtime } }));
  const output = failed ? `There was 1 failure:\n\n1) Case01Test::testFailure\nExpected failure\n\nFAILURES!\nTests: ${total}, Assertions: ${total}, Failures: 1.\n` : `OK (${total} tests, ${total} assertions)\n`;
  fs.writeFileSync(path.join(root, runtime, 'files', 'phpunit-output.log'), output);
  fs.writeFileSync(path.join(root, runtime, 'files', 'test-results.json'), JSON.stringify({ schema: 'wp-codebox/test-results/v1', status: failed ? 'failed' : 'passed', summary: { total, passed: total - failed, failed, skipped: 0, unknown: 0 }, suites: [], rawLogReferences: [{ path: 'files/phpunit-output.log', kind: 'phpunit-output' }] }));
  result(output, failed);
  process.exitCode = failed;
}
main().catch((error) => { console.error(error); process.exitCode = 97; });
NODE

setup() {
    export CASE_ARTIFACTS="$work/$1" CASE_MODE="$2"
    export HOMEBOY_WP_CODEBOX_ARTIFACTS_DIR="$CASE_ARTIFACTS/runtime"
    export HOMEBOY_INVOCATION_ARTIFACT_DIR="$CASE_ARTIFACTS/invocation"
    export HOMEBOY_TEST_RESULTS_FILE="$CASE_ARTIFACTS/results.json" HOMEBOY_TEST_FAILURES_FILE="$CASE_ARTIFACTS/failures.json"
    mkdir -p "$CASE_ARTIFACTS" "$HOMEBOY_INVOCATION_ARTIFACT_DIR"
}
run() {
    local expected="$1"; shift
    local status=0
    timeout 30 "$@" node --require "$work/job-resources.cjs" "$script_dir/wp-codebox-phpunit-adapter.mjs" > "$CASE_ARTIFACTS/log" 2>&1 || status=$?
    if [ "$status" -ne "$expected" ]; then
        printf 'Expected status %s, got %s (%s)\n' "$expected" "$status" "$CASE_ARTIFACTS" >&2
        tail -60 "$CASE_ARTIFACTS/log" >&2
        return 1
    fi
}
serial_count() {
    test "$(find "$CASE_ARTIFACTS" -maxdepth 1 -name '*.files' | wc -l)" -eq 1
}
parallel_membership() {
    test -f "$CASE_ARTIFACTS/overlap"
    jq -se 'add | length == 32 and (unique | length == 32) and all(.[]; contains("/Case"))' "$CASE_ARTIFACTS"/*.files >/dev/null
}

setup default serial
run 0 env HOMEBOY_SETTINGS_JSON="$settings"
serial_count
settings=$(jq -c '.wp_codebox_phpunit_parallel = true' <<< "$settings")
export HOMEBOY_SETTINGS_JSON="$settings"
setup parallel pass
run 0 env
parallel_membership
cmp "$work/default/results.json" "$CASE_ARTIFACTS/results.json"
jq -e '.total == 32 and .passed == 32 and .failed == 0 and .skipped == 0' "$HOMEBOY_TEST_RESULTS_FILE" >/dev/null
jq -e '.summary.total == 32 and .status == "passed"' "$HOMEBOY_INVOCATION_ARTIFACT_DIR/wp-codebox-phpunit/files/test-results.json" >/dev/null

setup weighted pass
jq -n '{times: ([range(1; 33) | {key: ("Case" + (if . < 10 then "0" else "" end) + tostring + "Test::testCase"), value: (if . == 1 then 100 else 1 end)}] | from_entries)}' > "$HOMEBOY_COMPONENT_PATH/.phpunit.result.cache"
run 0 env
parallel_membership
jq -se 'any(.[]; length == 1 and (.[0] | endswith("/Case01Test.php")))' "$CASE_ARTIFACTS"/*.files >/dev/null
rm "$HOMEBOY_COMPONENT_PATH/.phpunit.result.cache"

setup failure failure
run 1 env
parallel_membership
jq -e '.total == 32 and .passed == 31 and ([.failures[].test_id] == ["Case01Test::testFailure"])' "$HOMEBOY_TEST_FAILURES_FILE" >/dev/null
setup mismatch mismatch
run 1 env
parallel_membership
jq -e 'any(.parts[]; .diagnosis.cause == "phpunit_part_membership_mismatch")' "$HOMEBOY_INVOCATION_ARTIFACT_DIR/wp-codebox-phpunit/files/phpunit-execution-diagnosis.json" >/dev/null
setup crash crash
run 1 env
parallel_membership
grep -q 'part=part-1 status=failed' "$CASE_ARTIFACTS/log"
jq -e '.parts[] | select(.part == "part-1") | .termination.signal == "SIGKILL"' "$HOMEBOY_INVOCATION_ARTIFACT_DIR/wp-codebox-phpunit/files/phpunit-execution-diagnosis.json" >/dev/null
setup timeout timeout
run 124 env HOMEBOY_WORDPRESS_PHPUNIT_TIMEOUT_SECONDS=3
parallel_membership
grep -q 'part=part-1 status=failed exit=124 termination=timeout' "$CASE_ARTIFACTS/log"

setup cancel cancel
node --require "$work/job-resources.cjs" "$script_dir/wp-codebox-phpunit-adapter.mjs" > "$CASE_ARTIFACTS/log" 2>&1 &
pid=$!
deadline=$((SECONDS + 15))
while [ ! -f "$CASE_ARTIFACTS/overlap" ] && kill -0 "$pid" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep .02; done
kill -TERM "$pid"
status=0
while kill -0 "$pid" 2>/dev/null && [ "$SECONDS" -lt "$deadline" ]; do sleep .05; done
if kill -0 "$pid" 2>/dev/null; then kill -KILL "$pid"; fi
wait "$pid" || status=$?
test "$status" -eq 143
test -f "$CASE_ARTIFACTS/overlap"
test -z "$(find "$CASE_ARTIFACTS" -name '*.live' -print -quit)"

setup one-cpu serial
run 0 env FIXTURE_ALLOWED_CPUS=1
serial_count
setup quota serial
run 0 env FIXTURE_CPU_QUOTA=100000
serial_count
setup memory serial
run 0 env FIXTURE_MEMORY_LIMIT=2147483648
serial_count
setup selected serial
run 0 env HOMEBOY_WORDPRESS_PHPUNIT_TEST_FILE=Case01Test.php
serial_count
setup changed serial
run 0 env HOMEBOY_WORDPRESS_PHPUNIT_CHANGED_TEST_FILES=tests/Case01Test.php
serial_count
setup database serial
run 0 env HOMEBOY_SETTINGS_JSON="$(jq -c '.database_type = "mysql"' <<< "$settings")"
serial_count
setup coverage serial
run 0 env HOMEBOY_COVERAGE=1
serial_count
setup order serial
cp "$config" "$work/config"
perl -pi -e 's/<phpunit>/<phpunit executionOrder="reverse">/' "$config"
run 0 env
serial_count
cp "$work/config" "$config"
setup dependency serial
printf '\n/** @depends AnotherTest::testOther */\n' >> "$HOMEBOY_COMPONENT_PATH/tests/Case01Test.php"
run 0 env
serial_count
printf '<?php class Case01Test {}\n' > "$HOMEBOY_COMPONENT_PATH/tests/Case01Test.php"
setup lock serial
printf '\nflock(null, LOCK_EX);\n' >> "$HOMEBOY_COMPONENT_PATH/tests/Case01Test.php"
run 0 env
serial_count
setup small serial
find "$HOMEBOY_COMPONENT_PATH/tests" -name 'Case[012]*Test.php' -delete
run 0 env
serial_count
printf 'PHPUnit parallel parts smoke passed\n'
