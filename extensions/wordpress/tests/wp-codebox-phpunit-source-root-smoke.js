'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'homeboy-wp-codebox-phpunit-source-root-'));

try {
  const extensionPath = path.join(__dirname, '..');

  const componentPath = path.join(root, 'isolated-snapshot', 'phpunit-source-root-fixture');
  const sourceRoot = path.join(root, 'monorepo');
  const sourceSubpath = path.join('plugins', 'phpunit-source-root-fixture');
  const sourcePluginPath = path.join(sourceRoot, sourceSubpath);
  const generatedPath = path.join(sourcePluginPath, 'includes', 'react-admin', 'feature-config.php');
  fs.mkdirSync(path.join(sourcePluginPath, 'tests'), { recursive: true });
  fs.mkdirSync(componentPath, { recursive: true });
  fs.mkdirSync(path.join(sourceRoot, 'packages', 'php', 'monorepo-plugin'), { recursive: true });
  fs.writeFileSync(path.join(sourceRoot, 'packages', 'php', 'monorepo-plugin', 'composer.json'), '{}\n');
  fs.writeFileSync(path.join(sourcePluginPath, 'phpunit-source-root-fixture.php'), "<?php\n/* Plugin Name: PHPUnit Source Root Fixture */\n");
  fs.writeFileSync(path.join(sourcePluginPath, 'tests', 'ExampleTest.php'), "<?php\nfinal class ExampleTest extends WP_UnitTestCase {}\n");

  const prepareScript = path.join(sourcePluginPath, 'bin', 'generate-feature-config.php');
  fs.mkdirSync(path.dirname(prepareScript), { recursive: true });
  fs.writeFileSync(prepareScript, `#!/usr/bin/env php
<?php
$target = __DIR__ . '/../includes/react-admin/feature-config.php';
if (!is_dir(dirname($target))) {
    mkdir(dirname($target), 0777, true);
}
file_put_contents($target, "<?php return ['prepared' => true];\n");
`);
  fs.chmodSync(prepareScript, 0o755);

  const calls = path.join(root, 'wp-codebox-calls.log');
  const fakeWpCodebox = path.join(root, 'fixture-wp-codebox.js');
  fs.writeFileSync(fakeWpCodebox, `#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');
const args = process.argv.slice(2);
fs.appendFileSync(process.env.WP_CODEBOX_CALLS, JSON.stringify(args) + '\\n');
if (args[0] === '--version') {
  console.log('0.21.0');
  process.exit(0);
}
if (args.join(' ') === 'runtime descriptor --json') {
  console.log(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } }));
  process.exit(0);
}
if (process.argv[2] === 'recipe' && process.argv[3] === 'build') {
  const options = JSON.parse(fs.readFileSync(process.argv[process.argv.indexOf('--options') + 1], 'utf8'));
  fs.writeFileSync(process.argv[process.argv.indexOf('--output') + 1], JSON.stringify({
    schema: 'wp-codebox/workspace-recipe/v1',
    inputs: { extra_plugins: options.extra_plugins },
    workflow: { steps: [{ command: 'wordpress.phpunit', args: [] }] },
  }));
  process.exit(0);
}
const recipeIndex = process.argv.indexOf('--recipe');
if (process.argv[2] !== 'recipe-run' || recipeIndex < 0) {
  process.exit(2);
}
const recipe = JSON.parse(fs.readFileSync(process.argv[recipeIndex + 1], 'utf8'));
const extraPlugins = recipe.inputs.extra_plugins || [];
const plugin = extraPlugins.find((entry) => entry.slug === 'phpunit-source-root-fixture');
if (!plugin || plugin.source !== plugin.sourceRoot || plugin.sourceSubpath !== 'plugins/phpunit-source-root-fixture') {
  process.stderr.write('monorepo source root/subpath missing from phpunit plugin recipe input\\n');
  process.exit(10);
}
if (!fs.existsSync(path.join(plugin.source, 'packages', 'php', 'monorepo-plugin', 'composer.json'))) {
  process.stderr.write('monorepo composer path repository missing from phpunit source context\\n');
  process.exit(11);
}
if (!fs.existsSync(path.join(plugin.source, plugin.sourceSubpath, 'includes', 'react-admin', 'feature-config.php'))) {
  process.stderr.write('generated feature config missing before wp-codebox launch\\n');
  process.exit(12);
}
const artifacts = args[args.indexOf('--artifacts') + 1];
fs.mkdirSync(path.join(artifacts, 'runtime-fixture', 'files'), { recursive: true });
fs.writeFileSync(path.join(artifacts, 'latest-runtime.json'), JSON.stringify({ paths: { runtimeDirectory: 'runtime-fixture' } }));
fs.writeFileSync(path.join(artifacts, 'runtime-fixture', 'files', 'test-results.json'), JSON.stringify({
  schema: 'wp-codebox/test-results/v1', status: 'passed', summary: { total: 1, passed: 1, failed: 0, skipped: 0 },
}));
process.stdout.write(JSON.stringify({
  success: true,
  executions: [{ stdout: 'OK (1 test, 1 assertion)\\n' }],
}) + '\\n');
`);
  fs.chmodSync(fakeWpCodebox, 0o755);

  const resolveContextHelper = path.join(root, 'resolve-context-helper.sh');
  fs.writeFileSync(resolveContextHelper, `#!/usr/bin/env bash
homeboy_resolve_context() {
  PLUGIN_PATH="$HOMEBOY_COMPONENT_PATH"
  COMPONENT_ID="$HOMEBOY_COMPONENT_ID"
  EXTENSION_PATH="$HOMEBOY_EXTENSION_PATH"
}
`);
  fs.chmodSync(resolveContextHelper, 0o755);

  const run = (settings) => spawnSync('bash', [path.join(extensionPath, 'scripts', 'test', 'test-runner-wp-codebox.sh'), 'tests/ExampleTest.php'], {
    cwd: componentPath,
    encoding: 'utf8',
    env: {
      ...process.env,
      HOMEBOY_COMPONENT_ID: 'phpunit-source-root-fixture',
      HOMEBOY_COMPONENT_PATH: componentPath,
      HOMEBOY_EXTENSION_PATH: extensionPath,
      HOMEBOY_RUNTIME_RESOLVE_CONTEXT: resolveContextHelper,
      HOMEBOY_RUNTIME_RUNNER_STEPS: path.join(root, 'missing-runner-steps.sh'),
      HOMEBOY_WP_CODEBOX_BIN: fakeWpCodebox,
      HOMEBOY_WP_CODEBOX_ARTIFACTS_DIR: path.join(root, 'artifacts'),
      HOMEBOY_SETTINGS_JSON: JSON.stringify(settings),
      HOMEBOY_CORE_DIR: path.resolve(extensionPath, '../..'),
      WP_CODEBOX_CALLS: calls,
    },
  });

  const result = run({
    wp_codebox_source_root: sourceRoot,
    wp_codebox_source_subpath: sourceSubpath,
    wp_codebox_prepare_steps: [
      { command: 'php', args: ['bin/generate-feature-config.php'] },
    ],
  });
  assert.equal(result.status, 0, result.stderr || result.stdout);
  assert.equal(fs.existsSync(generatedPath), true);
  assert.match(result.stdout, /WP Codebox test run complete/);

  const missingRoot = path.join(root, 'host-only-checkout');
  const missingSubpath = 'plugins/not-staged';
  for (const [settings, missingPath, setting] of [
    [{ wp_codebox_source_root: missingRoot }, missingRoot, 'wp_codebox_source_root'],
    [{ wp_codebox_source_root: sourceRoot, wp_codebox_source_subpath: missingSubpath }, path.join(sourceRoot, missingSubpath), 'wp_codebox_source_subpath'],
  ]) {
    fs.rmSync(calls, { force: true });
    const invalid = run(settings);
    assert.equal(invalid.status, 1, invalid.stderr || invalid.stdout);
    const diagnostic = invalid.stderr.split('\n').find((line) => line.startsWith('Error: PHPUNIT_SOURCE_DIRECTORY_INVALID:'));
    assert.ok(diagnostic, invalid.stderr);
    assert.ok(diagnostic.includes(missingPath), diagnostic);
    assert.ok(diagnostic.includes(setting), diagnostic);
    assert.ok(!fs.existsSync(calls), 'WP Codebox must not be called for an invalid source directory, even for preflight');
  }

  console.log('WP Codebox PHPUnit source root smoke passed');
} finally {
  fs.rmSync(root, { recursive: true, force: true });
}
