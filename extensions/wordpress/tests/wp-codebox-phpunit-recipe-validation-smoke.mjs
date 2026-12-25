/**
 * Regression: Extra-Chill/homeboy#19563.
 *
 * 1. A recipe-run payload that carries a top-level `error` (for example a
 *    RecipeValidationError) and no executions must be diagnosed as
 *    `recipe_validation_failed`, with the error message and every issue
 *    surfaced in the PHPUNIT_ZERO_TESTS block and the diagnosis artifact,
 *    instead of the generic `recipe_run_no_executions`.
 * 2. A validation dependency shaped like a theme (style.css with
 *    `Theme Name:` and no plugin header) must be rejected before any recipe is
 *    built or run, naming the dependency, and the run must fail.
 * 3. A download WP Codebox itself could not complete is infrastructure, while
 *    an error the candidate can cause is not (Extra-Chill/homeboy#20769).
 *
 * External dependencies
 */
import { strict as assert } from 'node:assert';
import { chmod, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';

const extension = path.resolve(import.meta.dirname, '..');
const runner = path.join(extension, 'scripts/test/test-runner-wp-codebox.sh');
const root = await mkdtemp(path.join(os.tmpdir(), 'wp-codebox-phpunit-recipe-validation-'));
const component = path.join(root, 'sample-plugin');
const pluginDependency = path.join(root, 'helper-plugin');
const themeDependency = path.join(root, 'sample-theme');
const cli = path.join(root, 'wp-codebox');
const callLog = path.join(root, 'calls.log');
await mkdir(component, { recursive: true });
await mkdir(pluginDependency, { recursive: true });
await mkdir(themeDependency, { recursive: true });
await writeFile(path.join(component, 'sample-plugin.php'), '<?php\n/* Plugin Name: Sample Plugin */\n');
await writeFile(path.join(pluginDependency, 'helper-plugin.php'), '<?php\n/* Plugin Name: Helper Plugin */\n');
await writeFile(path.join(themeDependency, 'style.css'), '/*\nTheme Name: Sample Theme\n*/\n');
await writeFile(path.join(themeDependency, 'functions.php'), '<?php\n// theme functions\n');

const validationError = {
  name: 'RecipeValidationError',
  message: 'Recipe validation failed with 1 issue.',
  issues: [{ code: 'missing-path', path: '$.inputs.extra_plugins[0].pluginFile', message: 'File does not exist: /tmp/theme/theme.php' }],
};

await writeFile(cli, `#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
const args = process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(callLog)}, args.join(' ') + '\\n');
if (args.includes('--version')) { process.stdout.write('0.21.0'); process.exit(0); }
if (args.slice(-3).join(' ') === 'runtime descriptor --json') { process.stdout.write(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } })); process.exit(0); }
if (args[0] === 'recipe' && args[1] === 'build') {
  fs.writeFileSync(args[args.indexOf('--output') + 1], '{"schema":"wp-codebox/workspace-recipe/v1"}');
  process.exit(0);
}
const artifactRoot = args[args.indexOf('--artifacts') + 1];
fs.mkdirSync(artifactRoot, { recursive: true });
const fixture = JSON.parse(process.env.RECIPE_RUN_FIXTURE || '{}');
process.stdout.write(JSON.stringify(fixture.payload) + '\\n');
process.exitCode = fixture.exitCode === undefined ? 1 : fixture.exitCode;
`);
await chmod(cli, 0o755);

async function runScenario(name, fixture, dependencies) {
  await rm(callLog, { force: true });
  const artifacts = path.join(root, `${name}-artifacts`);
  const invocationArtifacts = path.join(root, `${name}-invocation`);
  await mkdir(invocationArtifacts, { recursive: true });
  await writeFile(path.join(invocationArtifacts, 'homeboy-artifact-manifest.json'), '{"schema":"homeboy/artifact-manifest/v1"}\n');
  const run = spawnSync(runner, [], {
    env: {
      ...process.env,
      RECIPE_RUN_FIXTURE: JSON.stringify(fixture),
      HOMEBOY_COMPONENT_PATH: component,
      COMPONENT_ID: 'sample-plugin',
      HOMEBOY_WP_CODEBOX_BIN: cli,
      HOMEBOY_WP_CODEBOX_ARTIFACTS_DIR: artifacts,
      HOMEBOY_INVOCATION_ARTIFACT_DIR: invocationArtifacts,
      HOMEBOY_WORDPRESS_DEPENDENCY_PATHS: dependencies.join('\n'),
      HOMEBOY_SETTINGS_JSON: '{}',
    },
    encoding: 'utf8',
    maxBuffer: 2 * 1024 * 1024,
  });
  const calls = existsSync(callLog) ? (await readFile(callLog, 'utf8')).split('\n').filter(Boolean) : [];
  return { run, calls, transcript: `${run.stdout || ''}${run.stderr || ''}`, publishedFiles: path.join(invocationArtifacts, 'wp-codebox-phpunit', 'files') };
}

let current = null;
try {
  // 1. RecipeValidationError with no executions: surfaced, not "no executions".
  for (const exitCode of [1, 0]) {
    current = await runScenario(`validation-error-exit-${exitCode}`, { payload: { success: false, executions: [], error: validationError }, exitCode }, [pluginDependency]);
    const { run, transcript, publishedFiles } = current;
    assert.notEqual(run.status, 0, 'a recipe validation error must fail the run');
    assert.match(transcript, /PHPUNIT_ZERO_TESTS cause=recipe_validation_failed/);
    assert.doesNotMatch(transcript, /recipe_run_no_executions/);
    assert.match(transcript, /recipe error: RecipeValidationError: Recipe validation failed with 1 issue\./);
    assert.match(transcript, /recipe issue: code=missing-path path=\$\.inputs\.extra_plugins\[0\]\.pluginFile message=File does not exist: \/tmp\/theme\/theme\.php/);
    const diagnosis = JSON.parse(await readFile(path.join(publishedFiles, 'phpunit-execution-diagnosis.json'), 'utf8'));
    assert.equal(diagnosis.cause, 'recipe_validation_failed');
    assert.equal(diagnosis.category, 'infrastructure');
    assert.equal(diagnosis.recipe_error.name, 'RecipeValidationError');
    assert.equal(diagnosis.recipe_error.message, validationError.message);
    assert.deepEqual(diagnosis.recipe_error.issues, validationError.issues);
    assert.match(diagnosis.detail, /missing-path/);
    const ledger = JSON.parse(await readFile(path.join(publishedFiles, 'recipe-run-steps.json'), 'utf8'));
    assert.equal(ledger.parse_status, 'no_executions');
    assert.deepEqual(ledger.recipe_error.issues, validationError.issues);
    const results = JSON.parse(await readFile(path.join(publishedFiles, 'test-results.json'), 'utf8'));
    assert.equal(results.status, 'failed');
  }

  // Other named errors are reported as a generic recipe-run failure.
  current = await runScenario('generic-error', { payload: { success: false, executions: [], error: { name: 'RuntimeBootError', message: 'boot failed' } } }, [pluginDependency]);
  assert.notEqual(current.run.status, 0);
  assert.match(current.transcript, /PHPUNIT_ZERO_TESTS cause=recipe_run_failed/);
  assert.match(current.transcript, /recipe error: RuntimeBootError: boot failed/);
  const genericDiagnosis = JSON.parse(await readFile(path.join(current.publishedFiles, 'phpunit-execution-diagnosis.json'), 'utf8'));
  assert.equal(genericDiagnosis.category, undefined);

  // Runtime download faults are infrastructure; candidate faults that merely
  // mention a download or URL, or name a missing one, are not.
  const pharUrl = 'https://raw.githubusercontent.com/wp-cli/builds/d2dd0416fa396699c7a1fffd6ae2eb7788819a71/phar/wp-cli.phar';
  const pharFailure = `Could not download "${pharUrl}".`;
  const phaseError = (phase, message, cause) => ({ name: 'RecipePhaseError', message: `Recipe phase ${phase} failed: ${message}`, code: 'recipe-phase-failed', phase, ...(cause ? { cause } : {}) });
  const startupAsset = (reason) => `Unable to resolve Playground startup asset wordpress-archive-cache for WordPress 6.9 from https://wordpress.org/wordpress-6.9.zip: ${reason}`;
  const recipeSource = (reason) => `Failed to download recipe source https://downloads.wordpress.org/plugin/helper.zip: ${reason}, final host downloads.wordpress.org)`;
  for (const [name, error, infrastructure] of [
    ['phar-issue-20769', phaseError('materialize_runtime_inputs', `Error when executing the blueprint step #2: ${pharFailure}`), true],
    ['phar-cause-chain', { name: 'Error', message: 'Runtime unavailable', cause: { name: 'ResourceDownloadError', message: pharFailure, cause: { name: 'TypeError', message: 'fetch failed', cause: { name: 'Error', message: 'read ECONNRESET', code: 'ECONNRESET' } } } }, true],
    ['phar-v0.64.1', phaseError('materialize_runtime_inputs', `Error when executing the blueprint step #2: Failed to download wp-cli.phar ${pharUrl}: network error: fetch failed (ECONNRESET) (after 4 attempts, final host raw.githubusercontent.com)`), true],
    ['startup-asset-network', phaseError('runtime_startup', startupAsset('fetch failed')), true],
    ['recipe-source-unavailable', { name: 'Error', message: recipeSource('HTTP 503 (after 4 attempts') }, true],
    ['startup-asset-missing', phaseError('runtime_startup', startupAsset('HTTP 404 Not Found')), false],
    ['recipe-source-missing', { name: 'Error', message: recipeSource('HTTP 404 (after 1 attempt') }, false],
    ['activation-mentions-download', phaseError('activate_plugins', `Plugin activation failed: PHP Fatal error: Uncaught Exception: ${pharFailure}`), false],
    ['boot-mentions-network', { name: 'RuntimeBootError', message: 'PHP Fatal error: fetch failed for https://example.test/feed: HTTP 503' }, false],
  ]) {
    current = await runScenario(name, { payload: { success: false, executions: [], error } }, [pluginDependency]);
    assert.notEqual(current.run.status, 0, name);
    const diagnosis = JSON.parse(await readFile(path.join(current.publishedFiles, 'phpunit-execution-diagnosis.json'), 'utf8'));
    assert.equal(diagnosis.category, infrastructure ? 'infrastructure' : undefined, name);
    assert.equal(diagnosis.cause, infrastructure ? 'runtime_download_failed' : 'recipe_run_failed', name);
    assert.ok(diagnosis.detail.includes(error.message), name);
    assert.equal(diagnosis.recipe_error.message, error.message, name);
    assert.equal(diagnosis.recipe_error.code, error.code, name);
    assert.equal(diagnosis.recipe_error.cause?.message, error.cause?.message, name);
    if (infrastructure) {
      assert.match(diagnosis.remediation, /re-gate/, name);
    }
  }

  // A truly empty payload keeps the existing cause.
  current = await runScenario('empty-payload', { payload: { success: false, executions: [] } }, [pluginDependency]);
  assert.match(current.transcript, /PHPUNIT_ZERO_TESTS cause=recipe_run_no_executions/);
  const emptyDiagnosis = JSON.parse(await readFile(path.join(current.publishedFiles, 'phpunit-execution-diagnosis.json'), 'utf8'));
  assert.equal(emptyDiagnosis.category, 'infrastructure');

  // 2. Theme-shaped validation dependency: rejected before recipe build/run.
  current = await runScenario('theme-dependency', { payload: { success: true, executions: [] }, exitCode: 0 }, [pluginDependency, themeDependency]);
  assert.notEqual(current.run.status, 0, 'a theme validation dependency must fail the run');
  assert.match(current.transcript, /PHPUNIT_THEME_DEPENDENCY_UNSUPPORTED: validation dependency 'sample-theme'/);
  assert.ok(current.transcript.includes(themeDependency), 'the rejection must name the dependency path');
  assert.match(current.transcript, /Automattic\/wp-codebox#2604/);
  assert.match(current.transcript, /validation_dependencies/);
  assert.doesNotMatch(current.transcript, /helper-plugin' \(/, 'plugin dependencies are not rejected');
  assert.equal(current.calls.some((call) => call.startsWith('recipe-run')), false, `recipe-run must not be invoked: ${current.calls.join(' | ')}`);
  assert.equal(current.calls.some((call) => call.startsWith('recipe build')), false, `recipe build must not be invoked: ${current.calls.join(' | ')}`);

  // A plugin that ships a style.css is still a plugin.
  await writeFile(path.join(pluginDependency, 'style.css'), '/*\nTheme Name: Not Really\n*/\n');
  current = await runScenario('plugin-with-style', { payload: { success: false, executions: [] } }, [pluginDependency]);
  assert.doesNotMatch(current.transcript, /PHPUNIT_THEME_DEPENDENCY_UNSUPPORTED/);
  assert.equal(current.calls.some((call) => call.startsWith('recipe-run')), true);
} catch (error) {
  if (current) {
    process.stderr.write(`${current.transcript}\n`);
  }
  throw error;
} finally {
  await rm(root, { recursive: true, force: true });
}

process.stdout.write('WP Codebox PHPUnit recipe validation smoke passed\n');
