/**
 * External dependencies
 */
import { strict as assert } from 'node:assert';
import { chmod, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';

const root = await mkdtemp(path.join(os.tmpdir(), 'wp-codebox-canonical-adapter-'));
const component = path.join(root, 'canonical-plugin@managed-worktree');
const sourceRoot = path.join(root, 'monorepo');
const sourceSubpath = 'plugins/canonical-plugin';
const dependency = path.join(root, 'db-touching-dependency');
const observed = path.join(root, 'observed.jsonl');
const cli = path.join(root, 'wp-codebox');
const results = path.join(root, 'results', 'bench.json');
const testResults = path.join(root, 'results', 'test.json');
const writeResults = path.join(root, 'write-test-results.sh');
await mkdir(component, { recursive: true });
await mkdir(dependency, { recursive: true });
await mkdir(path.join(sourceRoot, sourceSubpath), { recursive: true });
await writeFile(writeResults, `homeboy_write_test_results() { printf '{"total":%s,"passed":%s,"failed":%s,"skipped":%s}\n' "$1" "$2" "$3" "$4" > "$HOMEBOY_TEST_RESULTS_FILE"; }
`);
await writeFile(cli, `#!/usr/bin/env node
import { appendFile, mkdir, readFile, writeFile } from 'node:fs/promises';
const args = process.argv.slice(2);
if (args.includes('--version')) { process.stdout.write('0.21.0'); process.exit(0); }
if (args.slice(-3).join(' ') === 'runtime descriptor --json') { process.stdout.write(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } })); process.exit(0); }
await appendFile(process.env.OBSERVED, JSON.stringify(args) + '\\n');
if (args[0] === 'recipe' && args[1] === 'build') {
  const options = JSON.parse(await readFile(args[args.indexOf('--options') + 1], 'utf8'));
  await appendFile(process.env.OBSERVED, JSON.stringify({ options }) + '\\n');
  await writeFile(args[args.indexOf('--output') + 1], JSON.stringify({ schema: 'wp-codebox/workspace-recipe/v1' }));
  process.exit(0);
}
if (args[0] === 'recipe-run') {
  const artifacts = args[args.indexOf('--artifacts') + 1];
  await mkdir(artifacts + '/runtime-fixture/files', { recursive: true });
  await writeFile(artifacts + '/latest-runtime.json', JSON.stringify({ paths: { runtimeDirectory: 'runtime-fixture' } }));
  await writeFile(artifacts + '/runtime-fixture/files/test-results.json', JSON.stringify({ schema: 'wp-codebox/test-results/v1', status: 'passed', summary: { total: 1, passed: 1, failed: 0, skipped: 0 } }));
  process.stdout.write(JSON.stringify({ success: true, benchResults: { schema: 'homeboy/bench-results/v1', scenarios: [] } }));
}
`);
await chmod(cli, 0o755);

try {
  const settings = {
    wp_codebox_source_root: sourceRoot,
    wp_codebox_source_subpath: sourceSubpath,
    validation_dependencies: [component, dependency, dependency],
    wordpress_runtime_workloads: [{ id: 'canonical-workload', run: [] }],
    wordpress_runtime_blueprint: { steps: [] },
    wp_config_defines: { IS_ATOMIC: true },
    wp_codebox_bench_mounts: [{ source: path.join(component, 'db.php'), target: '/wordpress/wp-content/db.php', mode: 'readonly' }],
    wordpress_runtime_prepare_steps: [{ command: 'wordpress.wp-cli', args: ['command=option get home'] }],
    wordpress_runtime_post_steps: [{ command: 'wordpress.browser-probe', args: ['url=/'] }],
    wp_codebox_extra_plugins: [{ source: 'tests/support/harness-mu', slug: 'harness-mu', loadAs: 'mu-plugin' }],
  };
  const base = {
    HOMEBOY_COMPONENT_PATH: component,
    HOMEBOY_COMPONENT_ID: 'canonical-plugin',
    HOMEBOY_WP_CODEBOX_BIN: cli,
    OBSERVED: observed,
    HOMEBOY_SETTINGS_JSON: JSON.stringify(settings),
  };
  const extension = path.resolve(import.meta.dirname, '..');
  const runAdapter = (runner, env) => spawnSync(path.join(extension, runner), [], { env: { ...process.env, ...base, ...env }, encoding: 'utf8' });
  const benchRunner = 'scripts/bench/bench-runner-wp-codebox.sh';
  const phpunitRunner = 'scripts/test/test-runner-wp-codebox.sh';
  for (const [runner, setting, value, type] of [
    [phpunitRunner, 'wp_config_defines', '{"IS_ATOMIC":true}', 'string'],
    [benchRunner, 'wp_config_defines', '{"IS_ATOMIC":true}', 'string'],
    [phpunitRunner, 'wp_codebox_database_service', null, 'null'],
    [benchRunner, 'wordpress_runtime_blueprint', false, 'boolean'],
    [benchRunner, 'bench_env', [], 'array'],
  ]) {
    const rejected = runAdapter(runner, {
      HOMEBOY_SETTINGS_JSON: JSON.stringify({ ...settings, [setting]: value }),
    });
    const message = `${setting} must be a JSON object (received ${type}). Pass it with --setting-json '${setting}={...}'.`;
    assert.notEqual(rejected.status, 0, `${runner} accepted ${type} ${setting}`);
    assert.ok(rejected.stderr.includes(message), rejected.stderr);
  }
  // Rejected settings must not reach recipe build or execution; the recorded
  // calls below should come solely from these two valid invocations.
  const bench = runAdapter(benchRunner, { HOMEBOY_BENCH_RESULTS_FILE: results });
  assert.equal(bench.status, 0, bench.stderr);
  const phpunit = runAdapter(phpunitRunner, { HOMEBOY_TEST_RESULTS_FILE: testResults, HOMEBOY_RUNTIME_WRITE_TEST_RESULTS: writeResults });
  assert.equal(phpunit.status, 0, phpunit.stderr);
  assert.match(phpunit.stdout, /WP Codebox test run complete\./);
  const entries = (await readFile(observed, 'utf8')).trim().split('\n').map(JSON.parse);
  assert.deepEqual(entries.filter(Array.isArray).map((args) => args.slice(0, 2)), [
    ['recipe', 'build'], ['recipe-run', '--recipe'], ['recipe', 'build'], ['recipe-run', '--recipe'],
  ]);
  const options = entries.filter((entry) => entry.options).map((entry) => entry.options);
  for (const { wpConfigDefines } of options) {
    assert.deepEqual(wpConfigDefines, { IS_ATOMIC: true });
  }
  // A relative extra-plugin source resolves inside the component checkout.
  const harnessMu = { source: path.join(component, 'tests/support/harness-mu'), slug: 'harness-mu', loadAs: 'mu-plugin' };
  assert.deepEqual(options[0].extra_plugins, [
    { source: sourceRoot, sourceSubpath, slug: 'canonical-plugin', activate: false },
    harnessMu,
  ]);
  assert.deepEqual(options[0].mounts, [
    { source: path.join(component, 'db.php'), target: '/wordpress/wp-content/db.php', mode: 'readonly' },
  ]);
  // The PHPUnit recipe activates declared validation dependencies first and
  // never leaves the plugin under review inactive: an inactive target is
  // excluded from WP Codebox's activation phase and Composer autoloader
  // preloading, which produces a sandbox where nothing can execute.
  assert.deepEqual(options[1].extra_plugins, [
    { source: dependency, slug: 'db-touching-dependency', activate: true, composer: 'install' },
    { source: sourceRoot, sourceSubpath, sourceRoot, slug: 'canonical-plugin', activate: true },
    harnessMu,
  ]);
  // dependencyMounts is the managed PHPUnit bootstrap's load/activation order:
  // declared mu-plugins first so every activation sees the environment they
  // shape, then validation dependencies, and the target last.
  assert.deepEqual(options[1].dependencyMounts, [
    '/wordpress/wp-content/plugins/harness-mu',
    '/wordpress/wp-content/plugins/db-touching-dependency',
    '/wordpress/wp-content/plugins/canonical-plugin',
  ]);
  assert.deepEqual(options[1].mounts, [
    { source: path.join(extension, 'vendor'), target: '/wp-codebox-vendor', mode: 'readonly' },
    { source: path.join(extension, 'scripts/test/wp-cli-phpunit-bootstrap.php'), target: '/wp-codebox-wp-cli-bootstrap.php', mode: 'readonly' },
  ]);
  assert.deepEqual(options[1].preloadFiles, ['/wp-codebox-wp-cli-bootstrap.php']);
  assert.equal(options[1].multisite, false, 'phpunit recipe defaults to single-site when nothing requests multisite');
  assert.equal(options[0].workloads[0].id, 'canonical-workload');
  assert.deepEqual(options[0].prepareSteps, [{ command: 'wordpress.wp-cli', args: ['command=option get home'] }]);
  assert.deepEqual(options[0].postSteps, [{ command: 'wordpress.browser-probe', args: ['url=/'] }]);
  assert.equal(Object.hasOwn(options[0], 'wp_codebox_workloads'), false);
  assert.deepEqual(JSON.parse(await readFile(results, 'utf8')).scenarios, []);
  assert.deepEqual(JSON.parse(await readFile(testResults, 'utf8')), { total: 1, passed: 1, failed: 0, skipped: 0 });
} finally {
  await rm(root, { recursive: true, force: true });
}

console.log('WP Codebox canonical CLI adapters smoke passed.');
