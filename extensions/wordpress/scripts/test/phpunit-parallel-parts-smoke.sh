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
for n in $(seq -w 1 48); do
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
  if (args[0] === 'recipe') {
    const options = JSON.parse(fs.readFileSync(arg('--options')));
    if (process.env.CASE_MODE === 'start-failure' && options.changedTestFiles?.[0].endsWith('/Case48Test.php')) {
      process.exitCode = 9;
      return;
    }
    fs.copyFileSync(arg('--options'), arg('--output'));
    return;
  }
  const options = JSON.parse(fs.readFileSync(arg('--recipe')));
  const plugin = process.env.HOMEBOY_COMPONENT_PATH;
  const xml = fs.readFileSync(path.join(plugin, path.basename(options.phpunitXml)), 'utf8');
  const excludes = [...xml.matchAll(/<exclude>(.*?)<\/exclude>/g)].map((match) => match[1]);
  const files = fs.readdirSync(path.join(plugin, 'tests')).filter((file) => !excludes.includes(`tests/${file}`))
    .reverse().map((file) => `/wordpress/wp-content/plugins/data-machine/tests/${file}`);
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
  if (options.changedTestFiles?.length > 1) {
    const deadline = Date.now() + 10000;
    while (!fs.existsSync(path.join(run, 'overlap'))) {
      if (fs.readdirSync(run).filter((file) => file.endsWith('.live')).length > 1) fs.closeSync(fs.openSync(path.join(run, 'overlap'), 'a'));
      if (Date.now() > deadline) throw Error('parts did not overlap');
      await wait(20);
    }
  }
  if (mode === 'cancel' || (mode === 'timeout' && name === 'part-1' && path.basename(options.phpunitXml) !== 'later.xml')) await wait(20000);
  if (mode === 'shared-timeout') await wait(3000);
  fs.unlinkSync(live);
  if (mode === 'crash' && name === 'part-1') process.kill(process.pid, 'SIGKILL');
  const isFailure = (mode === 'failure' && selected.some((file) => file.endsWith('/Case48Test.php')))
    || (['split-only', 'shared-timeout'].includes(mode) && name === 'part-1');
  const isError = mode === 'split-only' && name === 'part-2';
  const failed = Number(isFailure || isError);
  const total = selected.length;
  const runtime = 'runtime-fixture';
  fs.mkdirSync(path.join(root, runtime, 'files', 'phpunit'), { recursive: true });
  fs.mkdirSync(path.join(root, runtime, 'logs'));
  fs.writeFileSync(path.join(root, runtime, 'logs', 'commands.log'), 'wordpress.phpunit\n');
  const matched = mode === 'mismatch' && name === 'part-1' ? total - 1 : total;
  const scope = options.changedTestFiles ? `SCOPED_TEST_FILES requested=${total} matched=${matched}\n` : '';
  fs.writeFileSync(path.join(root, runtime, 'files', 'phpunit', '.pg-test-result.txt'), `PLUGIN_DETECTED data-machine.php\n${scope}`);
  const junit = selected.map((file) => {
    const name = path.basename(file, '.php');
    const time = mode === 'failure' ? 2 : name === 'Case48Test' ? 100 : 1;
    return `<testsuite name="Fixture\\${name}" file="${file}" time="${time}"><testcase name="testCase" file="${file}" time="${time}"/></testsuite>`;
  }).join('\n');
  fs.writeFileSync(path.join(root, runtime, 'files', 'phpunit', '.wp-codebox-junit.xml'), `<testsuites><testsuite name="SQLite">${junit}</testsuite></testsuites>`);
  fs.writeFileSync(path.join(root, 'latest-runtime.json'), JSON.stringify({ paths: { runtimeDirectory: runtime } }));
  const output = isFailure ? `There was 1 failure:\n\n1) Fixture\\Case48Test::testFailure\nFailed asserting that 1 is identical to 0\n\nFAILURES!\nTests: ${total}, Assertions: ${total}, Failures: 1.\n`
    : isError ? `There was 1 error:\n\n1) Fixture\\Case36Test::testMissingClass\nError: Class "Fixture\\TestDouble" not found\n\nERRORS!\nTests: ${total}, Assertions: ${total}, Errors: 1.\n`
      : `OK (${total} tests, ${total} assertions)\n`;
  fs.writeFileSync(path.join(root, runtime, 'files', 'phpunit-output.log'), output);
  fs.writeFileSync(path.join(root, runtime, 'files', 'test-results.json'), JSON.stringify({ schema: 'wp-codebox/test-results/v1', status: failed ? 'failed' : 'passed', summary: { total, passed: total - failed, failed, skipped: 0, unknown: 0 }, suites: [], rawLogReferences: [
    { path: 'logs/commands.log', kind: 'commands-log' },
    { path: 'files/phpunit/.pg-test-result.txt', kind: 'phpunit-output' },
    { path: 'files/phpunit-output.log', kind: 'phpunit-output' },
  ] }));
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
    test "$(find "$CASE_ARTIFACTS" -maxdepth 1 -name 'part-*.files' | wc -l)" -eq 4
    jq -cs 'add' "$CASE_ARTIFACTS"/part-*.files | cmp "$work/serial-selection" -
}
confirmation() {
    test "$(grep -c 'confirming .* in one sandbox' "$CASE_ARTIFACTS/log")" -eq 1
    jq -c . "$CASE_ARTIFACTS/serial.files" | cmp "$work/serial-selection" -
}
no_confirmation() {
    test ! -e "$CASE_ARTIFACTS/serial.files"
    ! grep -q 'confirming .* in one sandbox' "$CASE_ARTIFACTS/log"
}

export HOMEBOY_SETTINGS_JSON="$settings"
setup opt-out serial
run 0 env -u HOMEBOY_TEST_DISCOVERY_CACHE_DIR HOMEBOY_SETTINGS_JSON="$(jq -c '.wp_codebox_phpunit_parallel = false' <<< "$settings")"
serial_count
jq -c . "$CASE_ARTIFACTS"/*.files > "$work/serial-selection"
setup parallel pass
run 0 env FIXTURE_CPU_QUOTA=max FIXTURE_ALLOWED_CPUS=32
parallel_membership
for part in "$CASE_ARTIFACTS"/part-*.files; do jq -e 'length == 12' "$part" >/dev/null; done
no_confirmation
shopt -s nullglob
timing_files=("$HOMEBOY_TEST_DISCOVERY_CACHE_DIR"/phpunit-timings-*.json)
test "${#timing_files[@]}" -eq 1
timings=${timing_files[0]}
jq -e '.secondsByFile | length == 48 and .["/wordpress/wp-content/plugins/data-machine/tests/Case48Test.php"] == 100' "$timings" >/dev/null
cp "$timings" "$work/passing-timings"
cmp "$work/opt-out/results.json" "$CASE_ARTIFACTS/results.json"
jq -e '.total == 48 and .passed == 48 and .failed == 0 and .skipped == 0' "$HOMEBOY_TEST_RESULTS_FILE" >/dev/null
jq -e '.summary.total == 48 and .status == "passed"' "$HOMEBOY_INVOCATION_ARTIFACT_DIR/wp-codebox-phpunit/files/test-results.json" >/dev/null

setup weighted pass
run 0 env
parallel_membership
jq -e 'length == 1 and (.[0] | endswith("/Case48Test.php"))' "$CASE_ARTIFACTS/part-1.files" >/dev/null

setup damaged pass
printf '{broken\n' > "$timings"
run 0 env
parallel_membership
for part in "$CASE_ARTIFACTS"/part-*.files; do jq -e 'length == 12' "$part" >/dev/null; done
cmp "$work/passing-timings" "$timings"

setup failure failure
run 1 env
confirmation
cmp "$work/passing-timings" "$timings"
jq -e '.total == 48 and .passed == 47 and ([.failures[].test_id] == ["Fixture\\Case48Test::testFailure"])' "$HOMEBOY_TEST_FAILURES_FILE" >/dev/null
setup split-only split-only
run 0 env
confirmation
jq -e '.total == 48 and .passed == 48 and .failures == []' "$HOMEBOY_TEST_FAILURES_FILE" >/dev/null
jq -e '.split_only_tests == ["Fixture\\Case48Test::testFailure", "Fixture\\Case36Test::testMissingClass"]' "$HOMEBOY_INVOCATION_ARTIFACT_DIR/wp-codebox-phpunit/files/phpunit-execution-diagnosis.json" >/dev/null
grep -Fxq 'PHPUNIT_SPLIT_ONLY_FAILURE:suite=default part=part-1 test=Fixture\Case48Test::testFailure' "$CASE_ARTIFACTS/log"
grep -Fxq 'PHPUNIT_SPLIT_ONLY_FAILURE:suite=default part=part-2 test=Fixture\Case36Test::testMissingClass' "$CASE_ARTIFACTS/log"
setup mismatch mismatch
run 0 env
confirmation
grep -Fxq 'PHPUNIT_SPLIT_ONLY_FAILURE:suite=default part=part-1 cause=phpunit_part_membership_mismatch' "$CASE_ARTIFACTS/log"
setup start-failure start-failure
run 0 env
confirmation
grep -Fxq 'PHPUNIT_SPLIT_ONLY_FAILURE:suite=default part=part-1 cause=phpunit_part_start_failed' "$CASE_ARTIFACTS/log"
setup crash crash
run 0 env
confirmation
jq -e '.parts[] | select(.part == "part-1") | .termination.signal == "SIGKILL"' "$HOMEBOY_INVOCATION_ARTIFACT_DIR/wp-codebox-phpunit/files/phpunit-execution-diagnosis.json" >/dev/null

setup timeout timeout
# A second sandbox suite and a host suite must still run after the first times out.
cp "$config" "$HOMEBOY_COMPONENT_PATH/later.xml"
printf '<phpunit/>\n' > "$HOMEBOY_COMPONENT_PATH/host.xml"
mkdir -p "$HOMEBOY_COMPONENT_PATH/vendor/bin"
printf '#!/usr/bin/env bash\nprintf "OK (3 tests, 3 assertions)\\n"\n' > "$HOMEBOY_COMPONENT_PATH/vendor/bin/phpunit"
chmod +x "$HOMEBOY_COMPONENT_PATH/vendor/bin/phpunit"
run 124 env HOMEBOY_WORDPRESS_PHPUNIT_TIMEOUT_SECONDS=3 HOMEBOY_SETTINGS_JSON="$(jq -c 'del(.wp_codebox_phpunit_config) | .wp_codebox_phpunit_suites = [
    {name: "timed", config: "phpunit.sqlite.xml.dist"}, {name: "later", config: "later.xml"}, {name: "host", config: "host.xml", runtime: "host"}
]' <<< "$settings")"
no_confirmation
grep -q 'part=part-1 status=failed exit=124 termination=timeout' "$CASE_ARTIFACTS/log"
grep -Fxq 'PHPUNIT_SUITE_RESULT:name=later status=passed' "$CASE_ARTIFACTS/log"
grep -Fxq 'PHPUNIT_SUITE_RESULT:name=host status=passed' "$CASE_ARTIFACTS/log"
timing_files=("$HOMEBOY_TEST_DISCOVERY_CACHE_DIR"/phpunit-timings-*.json)
test "${#timing_files[@]}" -eq 1 # The later passing suite must not write after a timeout.

setup shared-timeout shared-timeout
run 124 env HOMEBOY_WORDPRESS_PHPUNIT_TIMEOUT_SECONDS=5
confirmation
jq -e '.termination.result == "timeout"' "$HOMEBOY_INVOCATION_ARTIFACT_DIR/wp-codebox-phpunit/files/wp-codebox-timeout-diagnostics.json" >/dev/null

setup cancel cancel
rm "$timings"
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
no_confirmation
test ! -e "$timings"

setup one-cpu serial
run 0 env FIXTURE_ALLOWED_CPUS=1
serial_count
cmp "$work/passing-timings" "$timings"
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
find "$HOMEBOY_COMPONENT_PATH/tests" -name 'Case[0123]*Test.php' -delete
run 0 env
serial_count
jq -e '.secondsByFile | length == 9 and (has("/wordpress/wp-content/plugins/data-machine/tests/Case01Test.php") | not)' "$timings" >/dev/null
printf 'PHPUnit parallel parts smoke passed\n'
