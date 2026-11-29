/**
 * Regression: a component whose suites mix sandboxed WordPress integration
 * tests with plain host-PHP unit tests must be able to say which is which.
 *
 * Every declared suite previously ran inside a WP Codebox sandbox. Suites whose
 * tests bootstrap without WordPress matched none of the sandbox's discovery and
 * reported PHPUNIT_ZERO_TESTS, so components kept them in a raw shell step
 * outside the managed runner where they produced no counts and no attribution.
 *
 * External dependencies
 */
import { strict as assert } from 'node:assert';
import { chmod, copyFile, mkdir, mkdtemp, readFile, realpath, unlink, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';

const extension = path.resolve(import.meta.dirname, '..');
const runner = path.join(extension, 'scripts/test/test-runner.sh');
const writeResults = path.resolve(extension, '../../crates/homeboy-core/src/extension/runtime/write-test-results.sh');
const { adapters } = JSON.parse(await readFile(path.join(extension, 'wordpress.json'), 'utf8')).test.result_parse;
const root = await mkdtemp(path.join(os.tmpdir(), 'wp-codebox-phpunit-host-suite-'));
const component = path.join(root, 'sample-plugin');
const cli = path.join(root, 'wp-codebox');
await mkdir(path.join(root, 'gate-home'));

await mkdir(path.join(component, 'tests/Unit'), { recursive: true });
await mkdir(path.join(component, 'vendor/bin'), { recursive: true });
await writeFile(path.join(component, 'sample-plugin.php'), '<?php\n/* Plugin Name: Sample Plugin */\n');
await writeFile(path.join(component, 'tests/Unit/FirstTest.php'), '<?php\nuse PHPUnit\\Framework\\TestCase;\nfinal class FirstTest extends TestCase {}\n');

// A WordPress bootstrap and a standalone one, so runtime inference has real
// files to read rather than a stubbed answer.
await writeFile(path.join(component, 'tests/wp-bootstrap.php'), '<?php\nrequire getenv( "WP_TESTS_DIR" ) . "/includes/bootstrap.php";\n');
// The standalone bootstrap mentions WP_UnitTestCase in a docblock while
// deliberately not using it, which is what real components do. Inference must
// read code rather than comments or this suite is misclassified.
await writeFile(
  path.join(component, 'tests/plain-bootstrap.php'),
  '<?php\n/**\n * Existing tests extend WP_UnitTestCase and need WP_TESTS_DIR.\n * These do not.\n */\nfunction is_admin() { return false; }\nrequire __DIR__ . "/../vendor/autoload.php";\n',
);
await writeFile(
  path.join(component, 'phpunit-sandbox.xml.dist'),
  '<?xml version="1.0"?>\n<phpunit bootstrap="tests/wp-bootstrap.php"><testsuites><testsuite name="s"><directory>tests</directory></testsuite></testsuites></phpunit>\n',
);
await writeFile(
  path.join(component, 'phpunit-unit.xml.dist'),
  '<?xml version="1.0"?>\n<phpunit bootstrap="tests/plain-bootstrap.php"><testsuites><testsuite name="u"><directory>tests</directory></testsuite></testsuites></phpunit>\n',
);

// The component's own PHPUnit. A host suite must invoke this rather than the
// sandbox, so it records that it ran and honours HOST_PHPUNIT_OUTPUT.
await writeFile(path.join(component, 'vendor/bin/phpunit'), `#!/usr/bin/env node
import fs from 'node:fs';
fs.appendFileSync(process.env.CAPTURED_HOST_RUNS, process.argv.slice(2).join(' ') + '\\n');
process.stdout.write(process.env.HOST_PHPUNIT_OUTPUT || 'OK (7 tests, 9 assertions)\\n');
process.exitCode = Number(process.env.HOST_PHPUNIT_STATUS || 0);
`);
await chmod(path.join(component, 'vendor/bin/phpunit'), 0o755);

await writeFile(cli, `#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
const args = process.argv.slice(2);
if (args[0] === '--version') { process.stdout.write('0.21.0\\n'); process.exit(0); }
if (args.slice(-3).join(' ') === 'runtime descriptor --json') {
  process.stdout.write(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } }));
  process.exit(0);
}
if (args[0] === 'recipe' && args[1] === 'build') {
  const options = JSON.parse(fs.readFileSync(args[args.indexOf('--options') + 1], 'utf8'));
  fs.appendFileSync(process.env.CAPTURED_CONFIGS, options.phpunitXml + '\\n');
  fs.writeFileSync(args[args.indexOf('--output') + 1], '{"schema":"wp-codebox/workspace-recipe/v1"}');
  process.exit(0);
}
const artifactRoot = args[args.indexOf('--artifacts') + 1];
const runtime = path.join(artifactRoot, 'runtime-fixture');
fs.mkdirSync(path.join(runtime, 'files', 'phpunit'), { recursive: true });
fs.writeFileSync(path.join(artifactRoot, 'latest-runtime.json'), JSON.stringify({ paths: { runtimeDirectory: 'runtime-fixture' } }));
fs.writeFileSync(path.join(runtime, 'files', 'phpunit', '.pg-test-result.txt'), [
  'PLUGIN_DETECTED sample-plugin.php',
  'PLUGIN_ACTIVATE sample-plugin/sample-plugin.php',
  'PLUGIN_ACTIVATE_OK sample-plugin/sample-plugin.php stage=activation',
  'DISCOVERY: dirs=/wordpress/wp-content/plugins/sample-plugin/tests files=1 suffixes=Test.php prefixes=test- excludes=0 found=1',
  '',
].join('\\n'));
fs.writeFileSync(path.join(runtime, 'files', 'test-results.json'), JSON.stringify({
  schema: 'wp-codebox/test-results/v1',
  status: 'passed',
  summary: { total: 2, passed: 2, failed: 0, skipped: 0, unknown: 0 },
  suites: [],
}));
process.stdout.write(JSON.stringify({
  success: true,
  executions: [{ command: 'wordpress.phpunit', exitCode: 0, stdout: 'OK (2 tests, 2 assertions)\\n', stderr: '' }],
}));
`);
await chmod(cli, 0o755);

function execute(name, settings, { hostOutput = '', hostStatus = '0', hostOnly = false, discoveryOnly = false, binDirectory } = {}) {
  const capturedConfigs = path.join(root, `${name}-configs.txt`);
  const capturedHostRuns = path.join(root, `${name}-host-runs.txt`);
  const capturedComposerRuns = path.join(root, `${name}-composer-runs.txt`);
  const script = discoveryOnly ? path.join(extension, 'scripts/test/test-runner-wp-codebox.sh') : runner;
  const run = spawnSync('bash', [script], {
    env: {
      // Replace-mode gate: no login-shell environment or host HOME.
      PATH: binDirectory ? `${binDirectory}${path.delimiter}${process.env.PATH}` : process.env.PATH,
      HOME: path.join(root, 'gate-home'),
      TMPDIR: root,
      HOMEBOY_TEST_RESULTS_FILE: path.join(root, `${name}-results.json`),
      HOMEBOY_RUNTIME_WRITE_TEST_RESULTS: writeResults,
      HOMEBOY_EXTENSION_PATH: extension,
      HOMEBOY_RUNTIME_RUNNER_PRELUDE: path.join(path.dirname(writeResults), 'runner-prelude.sh'),
      HOMEBOY_RUNTIME_SETTINGS_HELPER: path.join(path.dirname(writeResults), 'settings.sh'),
      CAPTURED_CONFIGS: capturedConfigs,
      CAPTURED_HOST_RUNS: capturedHostRuns,
      CAPTURED_COMPOSER_RUNS: capturedComposerRuns,
      HOST_PHPUNIT_OUTPUT: hostOutput,
      HOST_PHPUNIT_STATUS: hostStatus,
      HOMEBOY_COMPONENT_PATH: component,
      COMPONENT_ID: 'sample-plugin',
      HOMEBOY_WP_CODEBOX_BIN: hostOnly ? path.join(root, 'missing-wp-codebox') : cli,
      HOMEBOY_WORDPRESS_PHPUNIT_DISCOVERY_ONLY: discoveryOnly ? '1' : '0',
      HOMEBOY_WP_CODEBOX_ARTIFACTS_DIR: path.join(root, `${name}-artifacts`),
      HOMEBOY_SETTINGS_JSON: JSON.stringify({ phpunit_no_tests: 'fail', wp_codebox_phpunit_bootstrap_mode: 'managed', ...settings }),
    },
    encoding: 'utf8',
  });
  return { run, capturedConfigs, capturedHostRuns, capturedComposerRuns };
}

// --- A host suite runs on the host and reports like any other suite --------
{
  const { run, capturedConfigs, capturedHostRuns } = execute('host', {
    wp_codebox_phpunit_suites: [
      { name: 'sandbox-suite', config: 'phpunit-sandbox.xml.dist' },
      { name: 'unit', config: 'phpunit-unit.xml.dist', runtime: 'host' },
    ],
  });
  assert.equal(run.status, 0, `expected a passing mixed-runtime run, got ${run.status}\n${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=sandbox-suite status=passed/);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=unit status=passed/);
  assert.deepEqual(JSON.parse(await readFile(path.join(root, 'host-results.json'), 'utf8')),
    { assertions: 9, total: 9, passed: 9, failed: 0, skipped: 0 });

  // The host suite must not have been built as a sandbox recipe.
  const configs = (await readFile(capturedConfigs, 'utf8')).trim().split('\n');
  assert.equal(configs.length, 1, `only the sandbox suite may build a recipe, got ${configs.length}`);
  assert.match(configs[0], /phpunit-sandbox\.xml\.dist$/);

  // It must have invoked the component's own PHPUnit with its own config.
  const hostRuns = (await readFile(capturedHostRuns, 'utf8')).trim().split('\n');
  assert.equal(hostRuns.length, 1, `expected exactly one host invocation, got ${hostRuns.length}`);
  assert.match(hostRuns[0], /--configuration phpunit-unit\.xml\.dist/);
}

// --- A failing host suite fails the phase and names itself -----------------
{
  const { run } = execute('host-fail', {
    wp_codebox_phpunit_suites: [
      { name: 'sandbox-suite', config: 'phpunit-sandbox.xml.dist' },
      { name: 'unit', config: 'phpunit-unit.xml.dist', runtime: 'host' },
    ],
  }, { hostOutput: 'Tests: 7, Assertions: 9, Failures: 2.\n', hostStatus: '2' });
  assert.notEqual(run.status, 0, 'expected a failing host suite to fail the phase');
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=sandbox-suite status=passed/);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=unit status=failed/);
  assert.deepEqual(JSON.parse(await readFile(path.join(root, 'host-fail-results.json'), 'utf8')),
    { assertions: 9, total: 9, passed: 7, failed: 2, skipped: 0 });
}

// --- A host suite that executes nothing is a failure, not a pass -----------
// This is the exact condition that made the sandbox misclassification look
// green-adjacent: zero tests must never read as success.
{
  const { run } = execute('host-empty', {
    wp_codebox_phpunit_suites: [
      { name: 'sandbox-suite', config: 'phpunit-sandbox.xml.dist' },
      { name: 'unit', config: 'phpunit-unit.xml.dist', runtime: 'host' },
    ],
  }, { hostOutput: 'No tests executed!\n', hostStatus: '0' });
  assert.notEqual(run.status, 0, 'a host suite executing zero tests must fail');
  assert.match(run.stdout, /executed zero tests/);
}

// --- A runtime contradicting its config fails with a specific diagnostic ---
// Inference alone previously produced seven silently failing suites; declaring
// the wrong runtime must produce one clear error instead.
{
  const { run } = execute('host-mismatch', {
    wp_codebox_phpunit_suites: [
      { name: 'sandbox-suite', config: 'phpunit-sandbox.xml.dist' },
      { name: 'unit', config: 'phpunit-unit.xml.dist' },
    ],
    wp_codebox_phpunit_bootstrap_mode: 'project',
  });
  assert.notEqual(run.status, 0, 'a standalone config declared as sandbox must fail');
  assert.match(`${run.stdout}${run.stderr}`, /bootstraps without WordPress; declare it as "host"/);
}

{
  const { run } = execute('sandbox-mismatch', {
    wp_codebox_phpunit_suites: [
      { name: 'sandbox-suite', config: 'phpunit-sandbox.xml.dist', runtime: 'host' },
      { name: 'unit', config: 'phpunit-unit.xml.dist', runtime: 'host' },
    ],
    wp_codebox_phpunit_bootstrap_mode: 'project',
  });
  assert.notEqual(run.status, 0, 'a WordPress config declared as host must fail');
  assert.match(`${run.stdout}${run.stderr}`, /bootstraps WordPress; declare it as "sandbox"/);
}

// --- Managed bootstrap must not infer from the config's own bootstrap ------
// Under managed bootstrap the runner supplies WordPress, so a sandbox suite
// may legitimately point at a WordPress-free bootstrap. Inferring there
// rejected correct declarations and took a consumer's main branch red.
{
  const { run } = execute('managed-no-inference', {
    wp_codebox_phpunit_suites: [
      { name: 'sandbox-suite', config: 'phpunit-unit.xml.dist' },
    ],
  });
  assert.equal(run.status, 0, `managed bootstrap must not infer runtime from the config, got ${run.status}\n${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=sandbox-suite status=passed/);
}

const hostOnlySettings = {
  wp_codebox_phpunit_bootstrap_mode: 'auto',
  wp_codebox_phpunit_suites: [{ name: 'unit', config: 'phpunit-unit.xml.dist', runtime: 'host' }],
};
await copyFile(path.join(component, 'phpunit-unit.xml.dist'), path.join(component, 'phpunit.xml'));
await copyFile(path.join(component, 'phpunit-sandbox.xml.dist'), path.join(component, 'phpunit.xml.dist'));

// Both routes work even when WP Codebox cannot be resolved. Verify the same
// parser invocation review test uses, both with the sidecar and with stdout.
for (const [name, suite, config, settings] of [
  ['host-only', 'unit', 'phpunit-unit.xml.dist', hostOnlySettings],
  ['auto', 'default', path.join(component, 'phpunit.xml'), { wp_codebox_phpunit_bootstrap_mode: undefined }],
]) {
  const { run, capturedConfigs, capturedHostRuns } = execute(name, settings, { hostOnly: true });
  assert.equal(run.status, 0, `${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, new RegExp(`PHPUNIT_SUITE_RESULT:name=${suite} status=passed`));
  await assert.rejects(readFile(capturedConfigs), { code: 'ENOENT' });
  assert.equal((await readFile(capturedHostRuns, 'utf8')).trim(), `--configuration ${config}`);
  const results = path.join(root, `${name}-results.json`);
  const stdout = path.join(root, `${name}-stdout.txt`);
  await writeFile(stdout, run.stdout);
  const expected = { total: 7, passed: 7, failed: 0, skipped: 0 };
  const expectedSidecar = { assertions: 9, ...expected };
  assert.deepEqual(JSON.parse(await readFile(results, 'utf8')), expectedSidecar);
  for (const input of [results, stdout]) {
    if (input === stdout) await unlink(results);
    const parsed = spawnSync('bash', [path.join(extension, 'scripts/test/parse-test-results.sh'), input, ...adapters], {
      env: { ...process.env, HOMEBOY_TEST_RESULTS_FILE: results, HOMEBOY_RUNTIME_WRITE_TEST_RESULTS: writeResults },
      encoding: 'utf8',
    });
    assert.equal(parsed.status, 0, parsed.stderr);
    assert.deepEqual(JSON.parse(await readFile(results, 'utf8')), input === results ? expectedSidecar : expected);
  }
}

{
  const { run, capturedHostRuns } = execute('host-only-discovery', hostOnlySettings, { hostOnly: true, discoveryOnly: true });
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(JSON.parse(run.stdout), { schema: 'wp-codebox/phpunit-discovery/v1', plugin_slug: 'sample-plugin', files: [] });
  await assert.rejects(readFile(capturedHostRuns), { code: 'ENOENT' });
}

{
  const { run } = execute('host-only-empty', hostOnlySettings, { hostOnly: true, hostOutput: 'No tests executed!\n' });
  assert.equal(run.status, 1);
  assert.match(run.stdout, /Host suite "unit" executed zero tests/);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=unit status=failed/);
  assert.deepEqual(JSON.parse(await readFile(path.join(root, 'host-only-empty-results.json'), 'utf8')),
    { assertions: 0, total: 0, passed: 0, failed: 0, skipped: 0 });
}

const phpunitStub = await readFile(path.join(component, 'vendor/bin/phpunit'), 'utf8');
await unlink(path.join(component, 'vendor/bin/phpunit'));
await unlink(path.join(component, 'phpunit.xml'));
const distConfig = path.join(component, 'phpunit.xml.dist');
await copyFile(path.join(component, 'phpunit-unit.xml.dist'), distConfig);
const autoSettings = { wp_codebox_phpunit_bootstrap_mode: 'auto' };

// A standalone default with no Composer manifest or binary is discoverable,
// but not runnable. Only this inferred suite may skip for a missing binary.
{
  const { run, capturedConfigs, capturedHostRuns } = execute('auto-missing-phpunit', autoSettings, { hostOnly: true });
  assert.equal(run.status, 0, `${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, /Inferred host suite "default" skipped: no executable component PHPUnit found/);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=default status=skipped/);
  await assert.rejects(readFile(capturedConfigs), { code: 'ENOENT' });
  await assert.rejects(readFile(capturedHostRuns), { code: 'ENOENT' });
}
for (const [suite, settings] of [
  ['unit', hostOnlySettings],
  ['default', { ...autoSettings, wp_codebox_phpunit_config: 'phpunit.xml.dist' }],
]) {
  const { run } = execute(`explicit-${suite}-missing-phpunit`, settings, { hostOnly: true });
  assert.equal(run.status, 1, `${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, /no executable component PHPUnit found \(checked vendor\/bin\/phpunit\)/);
  assert.match(run.stdout, new RegExp(`PHPUNIT_SUITE_RESULT:name=${suite} status=failed`));
}

// Match a component whose standalone tooling lives entirely in tools/.
const tools = path.join(component, 'tools');
const toolsBin = path.join(tools, 'installed', 'executables');
await mkdir(tools, { recursive: true });
await writeFile(path.join(tools, 'composer.json'), JSON.stringify({
  'require-dev': { 'phpunit/phpunit': '^9.0' },
  config: { 'vendor-dir': 'installed', 'bin-dir': '{$vendor-dir}/executables' },
}));

// No network or actual Composer install in the smoke. The stub records where
// it was called and creates a proxy only in the manifest's custom bin-dir.
const composerBin = path.join(root, 'composer-bin');
await mkdir(composerBin);
await writeFile(path.join(composerBin, 'composer'), `#!/usr/bin/env node
import fs from 'node:fs';
fs.writeFileSync(process.env.CAPTURED_COMPOSER_RUNS, JSON.stringify({ cwd: process.cwd(), args: process.argv.slice(2) }));
fs.mkdirSync('installed/executables', { recursive: true });
fs.writeFileSync('installed/executables/phpunit', ${JSON.stringify(phpunitStub)}, { mode: 0o755 });
`);
await chmod(path.join(composerBin, 'composer'), 0o755);
const toolOptions = { hostOnly: true, binDirectory: composerBin };
{
  const { run, capturedComposerRuns } = execute('tools-unlocked', autoSettings, toolOptions);
  assert.equal(run.status, 0, `${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=default status=skipped/);
  await assert.rejects(readFile(capturedComposerRuns), { code: 'ENOENT' });
}
await writeFile(path.join(tools, 'composer.lock'), '{}');
for (const name of ['tools-cold', 'tools-warm']) {
  const { run, capturedHostRuns, capturedComposerRuns } = execute(name, autoSettings, toolOptions);
  assert.equal(run.status, 0, `${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=default status=passed/);
  assert.equal((await readFile(capturedHostRuns, 'utf8')).trim(), `--configuration ${distConfig}`);
  if (name === 'tools-cold') {
    const install = JSON.parse(await readFile(capturedComposerRuns, 'utf8'));
    // process.cwd() reports the physical path, even when TMPDIR is a symlink.
    assert.equal(install.cwd, await realpath(tools));
    assert.equal(install.args[0], 'install');
    assert.ok(install.args.includes('--no-interaction'));
  } else {
    await assert.rejects(readFile(capturedComposerRuns), { code: 'ENOENT' });
  }
}

// Auto routing is optional only when the binary is absent, not when it runs
// and reports a real test failure.
{
  const { run } = execute('tools-test-failure', autoSettings, {
    ...toolOptions, hostOutput: 'Tests: 7, Assertions: 9, Failures: 2.\n', hostStatus: '2',
  });
  assert.equal(run.status, 2, `${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=default status=failed/);
}
await unlink(path.join(toolsBin, 'phpunit'));
{
  const { run, capturedComposerRuns } = execute('tools-vendor-present', hostOnlySettings, toolOptions);
  assert.equal(run.status, 1, `${run.stdout}\n${run.stderr}`);
  assert.match(run.stdout, /PHPUNIT_SUITE_RESULT:name=unit status=failed/);
  await assert.rejects(readFile(capturedComposerRuns), { code: 'ENOENT' });
}

process.stdout.write('wp-codebox-phpunit-host-suite-smoke: ok\n');
