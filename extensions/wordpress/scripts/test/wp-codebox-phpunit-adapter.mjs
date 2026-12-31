#!/usr/bin/env node
/**
 * External dependencies
 */
import { accessSync, constants, createWriteStream, realpathSync, statSync, statfsSync } from 'node:fs';
import { access, copyFile, lstat, mkdir, mkdtemp, readdir, readFile, realpath, rename, rm, unlink, writeFile } from 'node:fs/promises';
import { hostname, tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createRequire } from 'node:module';
import { setMaxListeners } from 'node:events';
/**
 * Internal dependencies
 */
import { createTimeoutLineRedactor, recipeRunProjection, readBoundedText, wpCodeboxTimeoutDiagnostics } from '../lib/wp-codebox-timeout-diagnostics.mjs';
import { detectProjectPhpunit, discoverPhpunitConfig, HARNESS_PHPUNIT_MAJOR, isPhpunitConfigName } from '../lib/wp-codebox-phpunit-discovery.mjs';
import { configuredWpCodeboxPhpunitTimeoutSeconds } from '../lib/wp-codebox-phpunit-timeout.mjs';
import { configuredWpCodeboxRuntimeCrashGraceSeconds, createWpCodeboxRuntimeCrashDetector } from '../lib/wp-codebox-runtime-crash.mjs';
import { applyLocalWorkspaceDependenciesBeforePrepare } from '../lib/local-workspace-prepare.mjs';
import { assertIsolatedDatabaseTarget } from '../lib/wordpress-database-isolation-guard.mjs';
import { validateObjectSettings } from '../lib/wp-codebox-object-settings.mjs';

import { createPhpunitSuiteResults, readPhpunitSuiteResults } from '../lib/phpunit-suite-results.mjs';
import { discoveryCache, discoveryDirectoryPaths, discoveryPath, discoveryXmlPaths } from './phpunit-discovery-cache.mjs';
import { parallelParts, sandboxSlots } from './phpunit-parallel-parts.mjs';
import { phpunitTimingCache } from './phpunit-timing-cache.mjs';
import { mergePhpunitPartArtifacts, partDiagnosis } from './phpunit-part-artifacts.mjs';

const sandboxCancellation = new AbortController();
setMaxListeners(0, sandboxCancellation.signal); // One listener per active sandbox.

const recordSuiteResults = createPhpunitSuiteResults(process.env.HOMEBOY_TEST_RESULTS_FILE);
const require = createRequire(import.meta.url);
const { compareVersions, formatWpCodeboxPreflightFailure, preflightWpCodeboxCommand } = require('../../lib/wp-codebox-runtime-selection.js');
const extensionManifest = require('../../wordpress.json');
const { theme_phpunit_minimum_version: themeMinimumVersion } = extensionManifest.wp_codebox;

// Diagnostic codes that describe a managed runtime service which never became
// usable, so nothing downstream of it could have run. `teardown-failed` is
// deliberately excluded: teardown happens after the workload, so a service that
// served the run and then failed to release is not why PHPUnit did not execute.
// Declared with the module constants because this file runs work at top level;
// a `const` sited next to its helper is still in its temporal dead zone when
// that top-level await reaches it.
const RUNTIME_SERVICE_PREEXECUTION_FAILURES = new Set(['provider-unavailable', 'provision-failed', 'readiness-failed', 'interrupted']);
// Zero-test diagnoses that mean a suite-owned changed-file scope selected
// nothing. These always fail the suite, independent of `phpunit_no_tests`.
const SCOPED_ZERO_TEST_CAUSES = new Set(['changed_file_filter_mismatch', 'changed_file_sandbox_path_untranslated']);
// The plugin-relative test directory `synthesizeManagedDefaultSuite` scans.
// `resolvePhpunitSuites` only ever leaves a suite's `config` empty for the
// single implicit suite it returns when neither wp_codebox_phpunit_config nor
// wp_codebox_phpunit_suites is declared -- every explicitly declared suite
// always carries one. Consumers that already declare either setting never
// reach that function, so they are unaffected by construction. Declared here,
// with the module's other top-level constants, for the same reason as
// RUNTIME_SERVICE_PREEXECUTION_FAILURES above.
const MANAGED_DEFAULT_SUITE_TEST_DIRECTORY = 'tests';

const settings = parseSettings(process.env.HOMEBOY_SETTINGS_JSON);
validateObjectSettings(settings, 'wp_config_defines', 'bench_env', 'wp_codebox_database_service');
// Fail closed before anything is prepared or installed: a DB target from the
// host environment, bench_env, or wp_config_defines would install the test site
// into that database instead of the one this runner provisions (#18886).
assertIsolatedDatabaseTarget({
  environment: process.env,
  settings,
  allowedEnvironmentNames: declaredDatabaseAdministrationEnvironmentNames(settings),
}, 'WordPress PHPUnit runner');
const discoveryOnly = process.env.HOMEBOY_WORDPRESS_PHPUNIT_DISCOVERY_ONLY === '1';
const phpunitTimeoutSeconds = configuredWpCodeboxPhpunitTimeoutSeconds(process.env, settings);
const hostProcess = configuredHostProcess(settings);
const runtimeCrashGraceSeconds = configuredWpCodeboxRuntimeCrashGraceSeconds(process.env, settings);
const requestedComponentPath = required(process.env.HOMEBOY_COMPONENT_PATH, 'HOMEBOY_COMPONENT_PATH');
const { componentPath, root, subpath, pluginSourceDirectory } = resolvePluginSource(requestedComponentPath, settings);
const scriptDirectory = path.dirname(fileURLToPath(import.meta.url));
const extensionRoot = path.resolve(scriptDirectory, '../..');
const harnessSource = path.join(extensionRoot, 'vendor');
const wpCliBootstrapSource = path.join(scriptDirectory, 'wp-cli-phpunit-bootstrap.php');
const wpCliBootstrapTarget = '/wp-codebox-wp-cli-bootstrap.php';
// Resolved WP Codebox invocation as an argv array, e.g.
// ['node', '/abs/packages/cli/dist/index.js'] or ['/abs/bin/wp-codebox'].
// Declared with the module's other top-level bindings: the statements below run
// before any later declaration is initialized.
let wpCodeboxCommandCache;
const NATIVE_MARIADB_CAPABILITY = 'runtime-service:mysql:native:mariadb';
const RUNTIME_SERVICE_CAPABILITIES_SCHEMA = 'wp-codebox/runtime-service-capabilities/v1';
const slug = process.env.HOMEBOY_COMPONENT_ID || process.env.COMPONENT_ID || path.basename(requestedComponentPath);
// A theme under test is mounted and activated by WP Codebox itself, never as a
// recipe plugin. Dependencies and extra plugins are always plugins.
const componentIsTheme = await isThemeShapedDirectory(pluginSourceDirectory);
const componentSandboxDirectory = componentIsTheme ? `/wordpress/wp-content/themes/${slug}` : sandboxPluginDirectory(slug);
// Where a declared suite executes. `sandbox` runs it inside WP Codebox;
// `host` runs it against the component checkout with the project's own
// PHPUnit, which is what components with WordPress-free unit suites otherwise
// hand-roll in a shell step outside the managed runner.
const PHPUNIT_SUITE_RUNTIMES = ['sandbox', 'host'];

const phpunitSuites = resolvePhpunitSuites(settings);
const configuredBootstrapMode = settings.wp_codebox_phpunit_bootstrap_mode || 'auto';
// Homeboy materializes the component's dependencies before invoking this adapter.
// Explicit managed mode still uses the harness regardless of what's installed.
const projectPhpunit = configuredBootstrapMode === 'managed' ? null : await detectProjectPhpunit(pluginSourceDirectory);
const defaultPhpunitConfig = phpunitSuites.some((suite) => !suite.config)
  ? discoverPhpunitConfig(pluginSourceDirectory, projectPhpunit?.major ?? HARNESS_PHPUNIT_MAJOR)
  : '';
await assertSuiteRuntimesMatchConfigs(phpunitSuites, pluginSourceDirectory, configuredBootstrapMode);
// Declaration is a routing signal even before a compatible config can be selected.
const hasPhpunitDeclaration = Boolean(defaultPhpunitConfig) || phpunitSuites.some((suite) => Boolean(suite.config))
  || Boolean(discoverPhpunitConfig(pluginSourceDirectory));
const [defaultSuite] = phpunitSuites;
let defaultProfile;
if (!defaultSuite.name && configuredBootstrapMode === 'auto') {
  defaultProfile = await resolvePhpunitProfile(settings, pluginSourceDirectory, defaultSuite.config);
  if (defaultProfile.environment === 'standalone-php') {
    // A config discovered on disk is optional when PHPUnit is missing. A
    // legacy explicit config still requests a test run.
    defaultSuite.allowMissingPhpunit = !defaultSuite.config;
    defaultSuite.name = 'default';
    defaultSuite.runtime = 'host';
    defaultSuite.config = defaultProfile.hostConfig;
  }
}
const sandboxSuites = phpunitSuites.filter((suite) => suite.runtime === 'sandbox');
const hostSuites = phpunitSuites.filter((suite) => suite.runtime === 'host');
const activeSuite = sandboxSuites[0];
if (activeSuite) {
  prepareSandboxRunner();
}
const invocationDirectory = await mkdtemp(path.join(tmpdir(), 'homeboy-wp-codebox-phpunit-'));
const artifacts = process.env.HOMEBOY_WP_CODEBOX_ARTIFACTS_DIR || path.join(invocationDirectory, 'artifacts');
if (!activeSuite) {
  try {
    if (discoveryOnly) {
      // This protocol lists sandbox files only. Never run the host suite to
      // answer a discovery request.
      process.stderr.write('WP Codebox PHPUnit discovery: computed\n');
      process.stdout.write(`${JSON.stringify({ schema: 'wp-codebox/phpunit-discovery/v1', plugin_slug: slug, files: [] })}\n`);
    } else {
      process.exitCode = await runHostSuites(hostSuites);
    }
  } finally {
    await rm(invocationDirectory, { recursive: true, force: true });
  }
  // Drain output before exiting: Homeboy captures both diagnostics and PHPUnit
  // summaries through pipes.
  await new Promise((resolve) => process.stdout.write('', resolve));
  process.exit(process.exitCode || 0);
}

// A managed-bootstrap component that declares neither wp_codebox_phpunit_config
// nor wp_codebox_phpunit_suites, and ships no compatible config, used to reach
// WP Codebox with an empty config and silently execute nothing. Resolving that
// here -- before anything sandbox-related is prepared -- means a component that
// ships tests just runs, and one that does not fails immediately with a named
// cause instead of a shape-of-success zero.
const managedDefaultSuiteMount = await synthesizeManagedDefaultSuite(activeSuite, pluginSourceDirectory, settings, slug, invocationDirectory);
const phpunitProfile = defaultProfile || await resolvePhpunitProfile(settings, pluginSourceDirectory, activeSuite.config);
const phpunitBootstrap = resolvePhpunitBootstrap(settings, phpunitProfile);
const topology = await resolveWordPressTopology(settings, pluginSourceDirectory);
const databaseService = resolveDatabaseService(settings, process.env);
if (!discoveryOnly) {
  requireDatabaseServiceCapability(databaseService);
  runPrepareSteps(settings.wp_codebox_prepare_steps, pluginSourceDirectory);
}
// Validation dependencies are external checkouts nobody built, so the recipe
// declares that they may need Composer preparation. It does not decide whether
// they do: WP Codebox owns the detection (no composer.json, or an existing
// vendor/autoload.php, are both no-ops) and owns running Composer for those
// sandbox dependencies.
//
// The component under review is deliberately absent from this: its vendor/ is
// produced by the declared dependency-materialization phase before the sandbox
// runner is invoked.
const dependencies = (discoveryOnly ? [] : await dependencyPaths(settings, [componentPath, pluginSourceDirectory])).map((source) => {
  const dependencySlug = path.basename(source).replace(/@[^/]+$/, '');
  return { source, slug: dependencySlug, sandboxDirectory: sandboxPluginDirectory(dependencySlug), composer: 'install' };
});
// WP Codebox mounts every validation dependency as a plugin and requires a
// `<slug>.php` entry file, so a theme dependency fails recipe validation and the
// run used to collapse into a silent zero-test result (Extra-Chill/homeboy#19563).
// Refuse it up front, before any recipe is built or run.
const themeDependencies = await themeShapedDependencies(dependencies);
if (themeDependencies.length > 0) {
  for (const { slug: dependencySlug, source } of themeDependencies) {
    process.stdout.write(`PHPUNIT_THEME_DEPENDENCY_UNSUPPORTED: validation dependency '${dependencySlug}' (${source}) is a WordPress theme. The WP Codebox PHPUnit backend cannot mount theme dependencies yet (Automattic/wp-codebox#2604); remove '${dependencySlug}' from validation_dependencies or guard the code that calls into it.\n`);
  }
  process.stderr.write(`WP Codebox PHPUnit refused ${themeDependencies.length} theme validation dependenc${themeDependencies.length === 1 ? 'y' : 'ies'}: ${themeDependencies.map(({ slug: dependencySlug, source }) => `${dependencySlug} (${source})`).join(', ')}\n`);
  await new Promise((resolve) => process.stdout.write('', resolve));
  process.exit(1);
}
const selectedTestFile = (process.env.HOMEBOY_WORDPRESS_PHPUNIT_TEST_FILE || '').trim();
// Host-relative form is what an operator reads in the diagnosis and provenance
// artifacts. The sandbox-absolute form is what WP Codebox can actually match.
// Keep both, deliberately, and hand each consumer the one it can use.
const changedTestFiles = discoveryOnly ? [] : phpunitChangedTestFiles();
const changedTestFileScope = resolveChangedTestFileScope(changedTestFiles);
// Per-suite scope (#14761): each suite receives only the changed files its own
// PHPUnit config declares. A suite that declares none of them receives no
// scope at all and runs its full declared set, so file selection can never
// replace or suppress what a suite declares — and a file no suite declares is
// reported as orphaned instead of being injected into every suite.
const suiteMemberships = discoveryOnly ? [] : await Promise.all(phpunitSuites.map(async (suite) => [suite, await readSuiteMembership(suite)]));
const suiteChangedScopeBySuite = new Map();
const declaringSuitesByChangedFile = new Map();
for (const [suite, membership] of suiteMemberships) {
  const declaredFiles = changedTestFiles.filter((file) => suiteDeclaresFile(membership, file));
  for (const file of declaredFiles) {
    if (!declaringSuitesByChangedFile.has(file)) {
      declaringSuitesByChangedFile.set(file, []);
    }
    declaringSuitesByChangedFile.get(file).push(suite.name || 'default');
  }
  if (suite.runtime !== 'host') {
    suiteChangedScopeBySuite.set(suite, resolveChangedTestFileScope(declaredFiles));
  }
}
const orphanedChangedTestFiles = changedTestFiles.filter((file) => !declaringSuitesByChangedFile.has(file));
// Test files each sandbox suite's own config declares through <directory>
// entries. A suite that declares test directories holding test files and then
// executes zero tests did not run what it owns (for example a sandbox whose
// WordPress source never resolved), so the default `phpunit_no_tests` skip must
// not report it as an empty pass. Only an explicit `phpunit_no_tests` setting
// opts back into tolerating that.
const declaredDirectoryTestFilesBySuite = new Map();
if (!discoveryOnly) {
  for (const [suite, membership] of suiteMemberships) {
    if (suite.runtime === 'sandbox' && membership.known && membership.directories.length > 0) {
      declaredDirectoryTestFilesBySuite.set(suite, {
        directories: membership.directories.map((directoryRule) => directoryRule.path),
        files: await findDeclaredTestFiles(componentPath, membership),
      });
    }
  }
}
if (!discoveryOnly) {
  for (const file of orphanedChangedTestFiles) {
    process.stdout.write(`PHPUNIT_ORPHANED_TEST_FILE:${file}\n`);
  }
  if (orphanedChangedTestFiles.length > 0) {
    process.stdout.write(`PHPUNIT_ORPHANED_TEST_FILES:count=${orphanedChangedTestFiles.length} action=none note=changed test files declared by no PHPUnit suite; reported instead of injected\n`);
  }
}
if (!discoveryOnly) {
  await requireHarness(harnessSource);
}
const extraPlugins = canonicalExtraPlugins(settings.wp_codebox_extra_plugins);
const baseOptions = clean({
  wordpressVersion: settings.wordpress_runtime_version,
  phpVersion: settings.wordpress_runtime_php_version,
  databaseType: settings.database_type,
  services: databaseService ? [databaseService.service] : undefined,
  pluginSlug: slug,
  selectedTestFile,
  phpunitArgs: process.argv.slice(2),
  env: settings.bench_env,
  wpConfigDefines: settings.wp_config_defines,
  multisite: topology.multisite,
  // Test runs already execute repository code natively on the runner
  // (composer, npm, build steps), so PHP's exec()/proc_open() may reach the
  // host shell there. Discovery only lists files and stays sandboxed.
  hostProcess,
});
const cancelOnTerm = () => sandboxCancellation.abort(143);
const cancelOnInt = () => sandboxCancellation.abort(130);
process.on('SIGTERM', cancelOnTerm);
process.on('SIGINT', cancelOnInt);
try {
  const runtimePreflight = preflightWpCodeboxCommand(wpCodeboxCommand());
  if (!runtimePreflight.ready) {
    throw new Error(formatWpCodeboxPreflightFailure(runtimePreflight, 'runtime'));
  }
  if (componentIsTheme) {
    requireThemeComponentSupport(runtimePreflight.selected.version);
  }
  const version = runtimePreflight.selected.version;
  if (discoveryOnly) {
    const result = await discoverSuite(activeSuite, phpunitProfile, phpunitBootstrap, version);
    process.stdout.write(`${JSON.stringify(result)}\n`);
  } else {
    process.stdout.write('Running PHPUnit tests via WP Codebox...\n');
    process.stdout.write(`  ${componentIsTheme ? 'Theme' : 'Plugin'}: ${slug} (${pluginSourceDirectory})\n`);
    process.stdout.write('  Backend: wp-codebox\n');
    const slots = await sandboxSlots();
    let exitCode = 0;
    // A later suite can still fail or be cancelled. Only a passing invocation
    // can publish timing history.
    const timingUpdates = [];
    for (const suite of sandboxSuites) {
      sandboxCancellation.signal.throwIfAborted();
      const profile = suite === activeSuite ? phpunitProfile : await resolvePhpunitProfile(settings, pluginSourceDirectory, suite.config);
      const bootstrap = suite === activeSuite ? phpunitBootstrap : resolvePhpunitBootstrap(settings, profile);
      const result = await runSandboxSuite(suite, profile, bootstrap, slots, version, timingUpdates).catch((error) => {
        if (error.exitCode !== 124) throw error;
        process.stderr.write(`${error.message}\n`);
        return { status: 'failed', exitCode: 124 };
      });
      if (suite.name) process.stdout.write(`PHPUNIT_SUITE_RESULT:name=${suite.name} status=${result.status}\n`);
      exitCode = suiteExitCode(exitCode, result.exitCode);
    }
    sandboxCancellation.signal.throwIfAborted();
    const hostExitCode = await runHostSuites(hostSuites);
    process.exitCode = suiteExitCode(exitCode, hostExitCode);
    if (!process.exitCode) {
      for (const update of timingUpdates) await update(sandboxCancellation.signal);
      sandboxCancellation.signal.throwIfAborted();
      process.stdout.write('WP Codebox test run complete.\n');
    }
  }
} catch (error) {
  if (!sandboxCancellation.signal.aborted) {
    if (!error.exitCode) throw error;
    process.stderr.write(`${error.message}\n`);
    process.exitCode = error.exitCode;
  }
} finally {
  await rm(invocationDirectory, { recursive: true, force: true });
  process.removeListener('SIGTERM', cancelOnTerm);
  process.removeListener('SIGINT', cancelOnInt);
  if (sandboxCancellation.signal.aborted) process.exitCode = sandboxCancellation.signal.reason;
}

function suiteOptions(suite, profile, bootstrap, plan, discover) {
  return {
    ...clean({
      ...baseOptions,
      ...recipePluginOptions(plan, discover),
      databaseType: discover ? 'sqlite' : baseOptions.databaseType,
      services: discover ? undefined : baseOptions.services,
      selectedTestFile: discover ? undefined : baseOptions.selectedTestFile,
      changedTestFiles: discover ? undefined : suiteChangedScopeBySuite.get(suite).sandbox,
      phpunitArgs: discover ? undefined : baseOptions.phpunitArgs,
      hostProcess: discover ? undefined : baseOptions.hostProcess,
      multisite: !discover && topology.multisite,
      discoveryOnly: discover,
      testRoot: profile.testRoot,
      phpunitXml: profile.config,
      cwd: profile.cwd,
      bootstrapMode: bootstrap.mode,
      projectBootstrap: bootstrap.projectBootstrap,
      preloadFiles: managedPreloadFiles(bootstrap.mode, suite.preloadFiles === null ? settings.wp_codebox_phpunit_preload_files : suite.preloadFiles, discover),
      mounts: [...canonicalMounts(settings.wp_codebox_phpunit_mounts), ...(suite === activeSuite && managedDefaultSuiteMount ? [managedDefaultSuiteMount] : []), ...(!discover ? [
        { source: harnessSource, target: '/wp-codebox-vendor', mode: 'readonly' },
        { source: wpCliBootstrapSource, target: wpCliBootstrapTarget, mode: 'readonly' },
      ] : [])],
    }),
    ...phpunitAutoloadOptions(bootstrap.mode),
  };
}

function suiteArtifactRoot(suite) {
  return path.join(artifacts, `wp-codebox-phpunit.${process.pid}${suite.name ? `.${suite.name}` : ''}`);
}

function suiteDeadline() {
  return performance.now() + phpunitTimeoutSeconds * 1000;
}

function remainingRecipeTime(deadline) {
  const remaining = Math.ceil(deadline - performance.now());
  if (remaining > 0) return remaining;
  const error = new Error('WP Codebox PHPUnit suite deadline expired.');
  error.exitCode = 124;
  throw error;
}

async function executeRecipe(options, root, profile, plan, deadline = suiteDeadline()) {
  const work = await mkdtemp(path.join(invocationDirectory, 'recipe-'));
  const optionsPath = path.join(work, 'options.json');
  const recipePath = path.join(work, 'recipe.json');
  await writeFile(optionsPath, `${JSON.stringify(options)}\n`);
  sandboxCancellation.signal.throwIfAborted();
  run(['recipe', 'build', 'phpunit', '--options', optionsPath, '--output', recipePath], remainingRecipeTime(deadline));
  await mkdir(root, { recursive: true });
  const args = ['recipe-run', '--recipe', recipePath, '--artifacts', root, '--json'];
  if (!options.discoveryOnly) {
    await applyDatabaseServiceAuthorization(recipePath);
    await persistRecipeEvidence(root, options, recipePath, profile, plan);
    if (databaseService?.boundary) {
      args.push('--approve-external-service-writes', '--policy', JSON.stringify(databaseService.policy));
    }
  }
  return runCaptured(args, deadline, root);
}

async function discoverSuite(suite, profile, bootstrap, version) {
  const plan = recipeActivationPlan(bootstrap.mode);
  const options = suiteOptions(suite, profile, bootstrap, plan, true);
  const cache = await discoveryCache(process.env.HOMEBOY_TEST_DISCOVERY_CACHE_DIR,
    () => discoveryInputs(version, options), validDiscoveryResult);
  const reused = await cache?.read();
  if (reused) {
    process.stderr.write('WP Codebox PHPUnit discovery: reused\n');
    return reused;
  }
  const root = path.join(suiteArtifactRoot(suite), 'discovery');
  try {
    const execution = await executeRecipe(options, root);
    sandboxCancellation.signal.throwIfAborted();
    if (execution.status !== 0 || execution.timedOut) {
      const stdout = (await readBoundedText(execution.stdoutPath, 8 * 1024)).text.trim();
      const stderr = (await readBoundedText(execution.stderrPath, 8 * 1024)).text.trim();
      const diagnostic = [stdout, stderr].filter(Boolean).join('\n');
      const exitCode = execution.timedOut ? 124 : execution.status;
      const error = new Error(`WP Codebox PHPUnit discovery failed with exit ${exitCode}${diagnostic ? `: ${diagnostic}` : '.'}`);
      if (exitCode === 124) error.exitCode = exitCode;
      throw error;
    }
    const result = await readDiscoveryResult(execution.stdoutPath, cache);
    process.stderr.write('WP Codebox PHPUnit discovery: computed\n');
    return result;
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

function hasExplicitPhpunitSelection(options) {
  return selectedTestFile || changedTestFiles.length || options.phpunitArgs?.length || process.env.HOMEBOY_TEST_SHARD_MANIFEST;
}

async function planSuiteParts(suite, profile, bootstrap, options, slots, version, timings) {
  // Keep scoped runs, coverage, and custom arguments on their serial owner.
  const parallel = settings.wp_codebox_phpunit_parallel ?? extensionManifest.settings.find(({ id }) => id === 'wp_codebox_phpunit_parallel').default;
  if (parallel !== true || slots < 2
    || bootstrap.mode !== 'managed' || databaseService || (options.databaseType && options.databaseType !== 'sqlite')
    || componentIsTheme || hasExplicitPhpunitSelection(options) || process.env.HOMEBOY_COVERAGE === '1'
    || compareVersions(version, '0.64.1') < 0
    || canonicalMounts(settings.wp_codebox_phpunit_mounts).some((mount) => mount?.mode !== 'readonly' || discoveryMountOverlapsComponent(mount?.target))) return [];
  const sourcePath = (file) => {
    const normalized = path.posix.normalize(file);
    return normalized.startsWith(`${componentSandboxDirectory}/`)
      ? path.join(pluginSourceDirectory, normalized.slice(componentSandboxDirectory.length + 1)) : null;
  };
  const configPath = suite === activeSuite && managedDefaultSuiteMount
    ? managedDefaultSuiteMount.source : sourcePath(profile.config) || profile.hostConfig;
  if (!configPath) return [];
  const xml = await readFile(configPath, 'utf8').catch(() => '');
  if (!xml || /\b(?:executionOrder|stopOn\w+)\s*=|<(?:coverage|logging|extensions)\b/i.test(xml)) return [];
  const { files } = await discoverSuite(suite, profile, bootstrap, version);
  return parallelParts(files, slots, sourcePath, timings?.read);
}

async function runSandboxSuite(suite, profile, bootstrap, slots, version, timingUpdates) {
  const plan = recipeActivationPlan(bootstrap.mode);
  const options = suiteOptions(suite, profile, bootstrap, plan, false);
  const root = suiteArtifactRoot(suite);
  // A selected subset cannot replace a full suite's history.
  const timings = hasExplicitPhpunitSelection(options) ? null : await phpunitTimingCache(
    process.env.HOMEBOY_TEST_DISCOVERY_CACHE_DIR,
    [componentSandboxDirectory, subpath, suite.name, profile.config, profile.cwd, profile.testRoot],
    componentSandboxDirectory,
  );
  const parts = await planSuiteParts(suite, profile, bootstrap, options, slots, version, timings);
  const deadline = suiteDeadline();
  const execute = async (runOptions, artifactRoot, expectedFiles) => {
    const execution = await executeRecipe(runOptions, artifactRoot, profile, plan, deadline);
    sandboxCancellation.signal.throwIfAborted();
    const prepared = await preparePhpunitArtifacts(artifactRoot, execution, suite, plan, expectedFiles);
    // A crash grace termination is confirmable if the suite still has time.
    // An unsplit execution keeps its existing crash verdict.
    const crashedPart = expectedFiles !== undefined && execution.termination.result === 'runtime_crash';
    const exitCode = execution.timedOut ? (crashedPart ? 1 : 124)
      : (execution.status || (['passed', 'skipped'].includes(prepared.status) ? 0 : 1));
    return { ...prepared, status: exitCode ? 'failed' : prepared.status, exitCode, termination: execution.termination };
  };
  const publish = async (result, sources = [result]) => {
    await parsePublishedArtifacts(await publishPhpunitArtifacts(result.directory));
    if (timings && result.status === 'passed') {
      const directories = sources.filter((source) => source.status === 'passed').map((source) => source.directory);
      timingUpdates.push((signal) => timings.write(directories, signal));
    }
    return result;
  };
  if (!parts.length) return publish(await execute(options, root));
  process.stdout.write(`WP Codebox PHPUnit: running ${parts.length} parallel parts for ${suite.name || 'default'}\n`);
  const settled = await Promise.allSettled(parts.map(async (files, index) => {
    const name = `part-${index + 1}`;
    const result = await execute({ ...options, changedTestFiles: files }, path.join(root, name), files.length);
    process.stdout.write(`PHPUNIT_PART_RESULT:suite=${suite.name || 'default'} part=${name} status=${result.status} exit=${result.exitCode} termination=${result.termination.signal || result.termination.result}\n`);
    return { ...result, name, files };
  }));
  sandboxCancellation.signal.throwIfAborted();
  const results = settled.map((entry, index) => {
    if (entry.status === 'fulfilled') return entry.value;
    const name = `part-${index + 1}`;
    const error = redactSecrets(String(entry.reason));
    process.stderr.write(`PHPUNIT_PART_RESULT:suite=${suite.name || 'default'} part=${name} status=failed: ${error}\n`);
    return { name, files: parts[index], status: 'failed', exitCode: entry.reason?.exitCode || 1, error };
  });
  const splitExitCode = results.reduce((code, part) => suiteExitCode(code, part.exitCode), 0);
  if (splitExitCode && splitExitCode !== 124 && performance.now() < deadline) {
    process.stdout.write(`WP Codebox PHPUnit: confirming ${suite.name || 'default'} in one sandbox\n`);
    const serial = await execute(options, path.join(root, 'serial'));
    const splitOnlyTests = serial.status === 'passed' ? await splitFailureIds(suite, results) : [];
    await writeFile(path.join(serial.directory, 'files', 'phpunit-execution-diagnosis.json'), `${JSON.stringify({
      ...serial.diagnosis,
      parts: results.map(partDiagnosis),
      split_only_tests: splitOnlyTests,
    }, null, 2)}\n`);
    return publish(serial);
  }
  const exitCode = splitExitCode ? 124 : 0;
  const status = exitCode ? 'failed' : results.every((part) => part.status === 'skipped') ? 'skipped' : 'passed';
  await mergePhpunitPartArtifacts(root, results, status, phpunitAggregate);
  return publish({ directory: root, status, exitCode }, results);
}

async function splitFailureIds(suite, parts) {
  const ids = new Set();
  for (const part of parts.filter(({ exitCode }) => exitCode)) {
    const partIds = new Set();
    if (part.directory) {
      const output = path.join(invocationDirectory, 'split-test-failures.json');
      try {
        runScript('parse-test-failures.sh', [part.directory, componentPath], { HOMEBOY_TEST_FAILURES_FILE: output });
        const parsed = await readFile(output, 'utf8').catch((error) => {
          if (error.code !== 'ENOENT') throw error;
          return '';
        });
        for (const { test_id, suite: failureSuite } of failureRecords(json(parsed, null))) {
          if (failureSuite !== 'wp-codebox-diagnostics' && typeof test_id === 'string' && test_id.includes('::')) {
            partIds.add(test_id);
          }
        }
      } finally {
        await rm(output, { force: true });
      }
    }
    const identity = `suite=${suite.name || 'default'} part=${part.name}`;
    for (const id of partIds) {
      ids.add(id);
      process.stdout.write(`PHPUNIT_SPLIT_ONLY_FAILURE:${identity} test=${id}\n`);
    }
    if (!partIds.size) {
      process.stdout.write(`PHPUNIT_SPLIT_ONLY_FAILURE:${identity} cause=${partDiagnosis(part).diagnosis.cause}\n`);
    }
  }
  return [...ids];
}

function suiteExitCode(previous, next) {
  return next === 124 ? next : previous || next;
}

async function runHostSuites(suites) {
  let exitCode = 0;
  for (const suite of suites) {
    const result = await runHostSuite(suite);
    if (result.diagnostic) {
      process.stdout.write(`${result.diagnostic}\n`);
    }
    process.stdout.write(`PHPUNIT_SUITE_RESULT:name=${suite.name} status=${result.status}\n`);
    exitCode = suiteExitCode(exitCode, result.exitCode);
  }
  return exitCode;
}

// Use only component-owned PHPUnit binaries, never a global or harness copy.
// Relative Composer settings are rooted in the owning project, including the
// conventional tools/ project used by components without root dev tooling.
async function resolveHostPhpunit(env, suiteArtifacts) {
  const projects = [];
  for (const directory of [pluginSourceDirectory, path.join(pluginSourceDirectory, 'tools')]) {
    let manifest;
    try {
      manifest = JSON.parse(await readFile(path.join(directory, 'composer.json'), 'utf8'));
    } catch {
      // Keep supporting an already installed root vendor/bin without a manifest.
      if (directory !== pluginSourceDirectory) { continue; }
    }
    const config = manifest?.config;
    const vendorSetting = env.COMPOSER_VENDOR_DIR || (typeof config?.['vendor-dir'] === 'string' && config['vendor-dir']) || 'vendor';
    const binSetting = env.COMPOSER_BIN_DIR || (typeof config?.['bin-dir'] === 'string' && config['bin-dir']) || '{$vendor-dir}/bin';
    const vendorDirectory = path.resolve(directory, vendorSetting);
    const binary = path.resolve(directory, binSetting.replaceAll('{$vendor-dir}', () => vendorSetting), 'phpunit');
    projects.push({ directory, manifest, vendorDirectory, binary });
  }

  async function isExecutable(binary) {
    try {
      await access(binary, constants.X_OK);
      return statSync(binary).isFile();
    } catch {
      return false;
    }
  }
  for (const { binary } of projects) {
    if (await isExecutable(binary)) { return { binary }; }
  }

  const installFailures = [];
  for (const { directory, manifest, vendorDirectory, binary } of projects) {
    if (!manifest) { continue; }
    try { await access(path.join(directory, 'composer.lock')); } catch { continue; }
    try {
      await access(vendorDirectory);
      continue;
    } catch (error) {
      if (error.code !== 'ENOENT') { continue; }
    }
    const install = spawnSync('composer', ['install', '--no-interaction', '--prefer-dist'], {
      cwd: directory,
      env: { ...env, COMPOSER_NO_DEV: '0' },
      encoding: 'utf8',
      timeout: phpunitTimeoutSeconds * 1000,
    });
    const logPath = path.join(suiteArtifacts, `composer-${directory === pluginSourceDirectory ? 'root' : 'tools'}.log`);
    await writeFile(logPath, `${install.stdout || ''}${install.stderr || ''}`);
    if (install.status !== 0) {
      installFailures.push(`Composer install in ${directory} failed (${install.error?.code || `exit ${install.status}`}); see ${path.basename(logPath)}.`);
    } else if (await isExecutable(binary)) {
      return { binary };
    }
  }
  const searched = projects.map(({ binary }) => path.relative(pluginSourceDirectory, binary)).join(', ');
  return { diagnostic: [`no executable component PHPUnit found (checked ${searched}).`, ...installFailures].join(' ') };
}

// Execute one host suite against the component checkout.
//
// A host suite's tests bootstrap without WordPress, so there is nothing for a
// sandbox to provide and its discovery matches none of their files. Running
// them here is what components already do by hand in a shell step; doing it
// through this path means the result reaches the same reporting as every
// sandboxed suite, with counts and per-suite attribution preserved.
async function runHostSuite(suite) {
  const suiteArtifacts = path.join(artifacts, `wp-codebox-phpunit.${process.pid}.${suite.name}`);
  await mkdir(suiteArtifacts, { recursive: true });

  const env = environmentWithoutDatabaseAdministration(declaredDatabaseAdministrationEnvironmentNames(settings));
  const { binary, diagnostic } = await resolveHostPhpunit(env, suiteArtifacts);
  if (!binary) {
    return suite.allowMissingPhpunit
      ? { status: 'skipped', exitCode: 0, diagnostic: `Inferred host suite "${suite.name}" skipped: ${diagnostic}` }
      : { status: 'failed', exitCode: 1, diagnostic: `Host suite "${suite.name}" cannot run: ${diagnostic} Install the component's PHPUnit dependencies before running host suites.` };
  }

  const logPath = path.join(suiteArtifacts, 'phpunit.log');
  const execution = spawnSync(binary, ['--configuration', suite.config], {
    cwd: pluginSourceDirectory,
    env,
    encoding: 'utf8',
    timeout: phpunitTimeoutSeconds * 1000,
    maxBuffer: 64 * 1024 * 1024,
  });
  const output = `${execution.stdout || ''}${execution.stderr || ''}`;
  await writeFile(logPath, output);

  const summary = parseHostPhpunitSummary(output);
  await recordSuiteResults(summary);
  await writeFile(
    path.join(suiteArtifacts, 'wp-codebox-phpunit-results.json'),
    `${JSON.stringify({ schema: 'wp-codebox/phpunit-results/v1', suite: suite.name, runtime: 'host', summary }, null, 2)}\n`,
  );

  process.stdout.write(output);

  if (execution.error?.code === 'ETIMEDOUT') {
    return { status: 'failed', exitCode: 124, summary };
  }
  if (execution.status !== 0) {
    return { status: 'failed', exitCode: execution.status || 1, summary };
  }
  // A host suite that executed nothing is the failure this runtime exists to
  // prevent being reported as a pass.
  if (summary.total === 0) {
    return {
      status: 'failed',
      exitCode: 1,
      summary,
      diagnostic: `Host suite "${suite.name}" executed zero tests. Check that ${suite.config} declares a non-empty testsuite.`,
    };
  }
  return { status: 'passed', exitCode: 0, summary };
}

// Read counts from PHPUnit's own summary line so a host suite reports the same
// shape as a sandboxed one rather than a bare pass/fail.
function parseHostPhpunitSummary(output) {
  const ok = output.match(/OK \((\d+) tests?, (\d+) assertions?\)/);
  if (ok) {
    return { total: Number(ok[1]), passed: Number(ok[1]), failed: 0, skipped: 0, assertions: Number(ok[2]) };
  }
  const counts = output.match(/Tests:\s*(\d+)[^\n]*/);
  if (!counts) {
    return { total: 0, passed: 0, failed: 0, skipped: 0, assertions: 0 };
  }
  const line = counts[0];
  const read = (label) => Number(line.match(new RegExp(`${label}:\\s*(\\d+)`))?.[1] || 0);
  const total = Number(counts[1]);
  const failed = read('Failures') + read('Errors');
  const skipped = read('Skipped') + read('Incomplete');
  return { total, passed: Math.max(0, total - failed - skipped), failed, skipped, assertions: read('Assertions') };
}

async function readDiscoveryResult(stdoutPath, cache) {
  const payload = JSON.parse(await readFile(stdoutPath, 'utf8'));
  const execution = Array.isArray(payload?.executions)
    ? payload.executions.find((entry) => entry?.command === 'wordpress.phpunit')
    : undefined;
  const result = JSON.parse(execution?.stdout || 'null');
  if (!validDiscoveryResult(result)) {
    throw new Error('WP Codebox returned an invalid PHPUnit discovery result.');
  }
  if (payload.success === true && execution.exitCode === 0) {
    await cache?.write(result);
  }
  return result;
}
function validDiscoveryResult(result) {
  return result?.schema === 'wp-codebox/phpunit-discovery/v1'
    && result.plugin_slug === slug
    && Array.isArray(result.files)
    && result.files.every((file) => typeof file === 'string' && file.startsWith('/'));
}

// This projection owns the discovery inputs. It bounds the filesystem that
// canonical WP Codebox discovery can see; it does not reproduce its matching
// or return a locally generated file list.
async function discoveryInputs(codeboxVersion, options) {
  // Only reuse on runners with the audited discovery-only recipe: it
  // returns before installing or activating the recipe's plugins.
  if (compareVersions(codeboxVersion, '0.64.1') < 0
    || !/^[a-zA-Z0-9_-]+$/.test(slug)
    || componentIsTheme
    || options.mounts?.some((mount) => mount !== managedDefaultSuiteMount && discoveryMountOverlapsComponent(mount?.target))
    // Additional plugins are not loaded, but can still shadow the target mount.
    || extraPlugins.some((plugin) => plugin.loadAs !== 'mu-plugin'
      && discoveryMountOverlapsComponent(sandboxPluginDirectory(plugin.slug)))
    || options.cwd !== componentSandboxDirectory) {
    throw new Error('PHPUnit discovery inputs are not bounded to a static component');
  }
  const relative = (sandboxPath) => {
    if (!sandboxPath.startsWith('/')) return sandboxPath;
    if (sandboxPath === componentSandboxDirectory) return '';
    if (sandboxPath.startsWith(`${componentSandboxDirectory}/`)) return sandboxPath.slice(componentSandboxDirectory.length + 1);
    throw new Error('PHPUnit path is outside the component');
  };
  await discoveryPath(root, subpath || '', 'directory');
  // Require the conventional entrypoint so WP Codebox need not inspect
  // unrelated PHP bodies to resolve the component mount.
  await discoveryPath(pluginSourceDirectory, `${slug}.php`, 'file');
  const config = relative(options.phpunitXml || '');
  const configs = new Set((await readdir(pluginSourceDirectory)).filter(isPhpunitConfigName));
  for (const suite of phpunitSuites) {
    if (suite.config) configs.add(relative(suite.config));
  }
  if (config) configs.add(config);
  const configInputs = [];
  const testRoot = relative(options.testRoot);
  await discoveryPath(pluginSourceDirectory, testRoot, 'directory');
  const directories = new Set([testRoot]);
  const files = new Set();
  for (const name of [...configs].sort()) {
    const source = managedDefaultSuiteMount && name === config
      ? managedDefaultSuiteMount.source
      : await discoveryPath(pluginSourceDirectory, name, 'file');
    const xml = await readFile(source);
    configInputs.push([name, discoveryHash(xml)]);
    for (const [type, value] of discoveryXmlPaths(xml)) {
      const base = path.posix.dirname(name);
      const candidate = value.startsWith('/') ? relative(value) : base === '.' ? value : `${base}/${value}`;
      if (type === 'directory') {
        directories.add(candidate);
      } else {
        await discoveryPath(pluginSourceDirectory, candidate, 'file');
        files.add(candidate);
      }
    }
  }
  const paths = await Promise.all([...directories].sort().map(async (directory) => [
    directory, await discoveryDirectoryPaths(pluginSourceDirectory, directory),
  ]));
  if (Object.entries(process.env).some(([name, value]) => value && /^(WP_CODEBOX_(PHP_WASM_|RUNTIME_OVERLAY_)|NODE_(OPTIONS|PATH)$)/.test(name))) {
    throw new Error('PHPUnit runtime has external overrides');
  }
  return {
    configs: configInputs,
    paths,
    files: [...files].sort(),
    // Discovery returns before WordPress and PHPUnit bootstrap. Keep the
    // effective sandbox paths (including their original spelling in the
    // result) and runtime version selections, not host paths or boot options.
    options: {
      pluginSlug: options.pluginSlug,
      cwd: options.cwd,
      phpunitXml: options.phpunitXml ?? null,
      testRoot: options.testRoot,
      wordpressVersion: options.wordpressVersion ?? null,
      phpVersion: options.phpVersion ?? null,
    },
    environment: Object.entries(process.env)
      .filter(([name]) => /^(?:LANG$|LC_)/.test(name))
      .sort(([a], [b]) => a.localeCompare(b)),
    runner: [await discoveryRunnerIdentity(), codeboxVersion, extensionManifest.version, process.version,
      await Promise.all([
        import.meta.url,
        new URL('./phpunit-discovery-cache.mjs', import.meta.url),
        new URL('./phpunit-discovery-input-paths.php', import.meta.url),
        new URL('../lib/wp-codebox-phpunit-discovery.mjs', import.meta.url),
      ].map(async (source) => discoveryHash(await readFile(new URL(source)))))],
  };
}

function discoveryMountOverlapsComponent(value) {
  // WP Codebox treats backslashes as separators and strips surrounding
  // whitespace and trailing slashes from mount targets.
  if (typeof value !== 'string') return true;
  const target = value.trim().replaceAll('\\', '/');
  if (!target.startsWith('/')) return true;
  const normalized = path.posix.normalize(target).replace(/\/$/, '');
  return normalized === componentSandboxDirectory
    || normalized.startsWith(`${componentSandboxDirectory}/`)
    || componentSandboxDirectory.startsWith(`${normalized}/`);
}

// Distinguish commands rebuilt in place with the same reported version.
async function discoveryRunnerIdentity() {
  const argv = wpCodeboxCommand();
  if (argv.length !== 1 && !(argv.length === 2 && path.basename(argv[0]) === 'node' && path.isAbsolute(argv[1]))) {
    throw new Error('unsupported WP Codebox command shape for discovery reuse');
  }
  const entry = argv.at(-1);
  const candidates = entry.includes('/') ? [path.resolve(componentPath, entry)]
    : (process.env.PATH || '').split(path.delimiter).map((directory) => path.resolve(componentPath, directory, entry));
  for (const candidate of candidates) {
    let resolved;
    try {
      resolved = await realpath(candidate);
      await access(resolved, argv.length === 1 ? constants.X_OK : constants.R_OK);
    } catch {
      continue;
    }
    // Resolve aliases in the gate's HOME and keep checkout-local commands
    // relative to the source root so the same build can move with a checkout.
    const checkoutRelative = path.relative(await realpath(root), resolved);
    const install = checkoutRelative.startsWith(`..${path.sep}`) || checkoutRelative === '..' || path.isAbsolute(checkoutRelative)
      ? resolved : checkoutRelative;
    return [argv.length, install, discoveryHash(await readFile(resolved))];
  }
  throw new Error('cannot identify WP Codebox runner');
}

function discoveryHash(value) {
  return createHash('sha256').update(value).digest('hex');
}

async function runCaptured(args, deadline, artifactRoot) {
  const logsDirectory = path.join(artifactRoot, 'logs');
  const stdoutPath = path.join(logsDirectory, 'recipe-run.stdout.log');
  const stderrPath = path.join(logsDirectory, 'recipe-run.stderr.log');
  await mkdir(logsDirectory, { recursive: true });
  const cancellation = sandboxCancellation.signal;
  cancellation.throwIfAborted();
  const secretValues = configuredSecretValues();
  const timeoutMs = remainingRecipeTime(deadline);

  return new Promise((resolve, reject) => {
    const [command, ...prefix] = wpCodeboxCommand();
    const child = spawn(command, [...prefix, ...args], { cwd: componentPath, stdio: ['ignore', 'pipe', 'pipe'], detached: true });
    const stdoutFile = createWriteStream(stdoutPath);
    const stderrFile = createWriteStream(stderrPath);
    const stdoutRedactor = createTimeoutLineRedactor(secretValues);
    const stderrRedactor = createTimeoutLineRedactor(secretValues);
    const crashDetector = createWpCodeboxRuntimeCrashDetector();
    let childError;
    let stopReason;
    let crashTimer;
    const startedAt = Date.now();
    let stdoutPreview = Buffer.alloc(0);
    let escalation;
    const terminate = () => {
      if (escalation) return;
      killChildGroup(child, 'SIGTERM');
      // A descendant can ignore SIGTERM after the CLI has been reaped.
      escalation = new Promise((done) => setTimeout(() => {
        killChildGroup(child, 'SIGKILL');
        done();
      }, 5000));
    };
    cancellation.addEventListener('abort', terminate, { once: true });
    const timer = setTimeout(() => {
      stopReason ||= 'timeout';
      terminate();
    }, timeoutMs);

    // A wasm trap the runtime never claimed will not resolve on its own, so
    // stop paying the full budget for it. The grace window is what keeps this
    // safe: a run that recovers and finishes inside it is left alone.
    const armCrashDeadline = (chunk) => {
      if (crashTimer || runtimeCrashGraceSeconds === 0 || !crashDetector.write(chunk)) {
        return;
      }
      const crash = crashDetector.crash();
      process.stdout.write(`WP Codebox runtime crash detected (${crash.id}): ${crash.message}\n`);
      process.stdout.write(`Terminating the recipe-run in ${runtimeCrashGraceSeconds}s unless it completes first.\n`);
      crashTimer = setTimeout(() => {
        stopReason ||= 'runtime_crash';
        terminate();
      }, runtimeCrashGraceSeconds * 1000);
    };

    child.stdout.on('data', (chunk) => {
      if (stdoutPreview.byteLength < 128 * 1024) {
        stdoutPreview = Buffer.concat([stdoutPreview, chunk.subarray(0, (128 * 1024) - stdoutPreview.byteLength)]);
      }
      armCrashDeadline(chunk);
      chunk = stdoutRedactor.write(chunk);
      stdoutFile.write(chunk);
    });
    child.stderr.on('data', (chunk) => {
      armCrashDeadline(chunk);
      chunk = stderrRedactor.write(chunk);
      stderrFile.write(chunk);
    });
    child.on('error', (error) => { childError = error; });
    child.on('close', (status, signal) => {
      clearTimeout(timer);
      clearTimeout(crashTimer);
      cancellation.removeEventListener('abort', terminate);
      if (signal && !escalation) killChildGroup(child, 'SIGKILL');
      const stdoutTail = stdoutRedactor.end();
      const stderrTail = stderrRedactor.end();
      stdoutFile.write(stdoutTail);
      stderrFile.write(stderrTail);
      stdoutFile.end();
      stderrFile.end();
      Promise.all([
        new Promise((done) => stdoutFile.on('finish', done)),
        new Promise((done) => stderrFile.on('finish', done)),
        escalation,
      ]).then(() => {
        if (childError) {
          reject(childError);
          return;
        }
        const runtimeCrash = crashDetector.crash();
        resolve({
          status: status ?? 1,
          stdoutPath,
          stderrPath,
          stdoutPreview: stdoutPreview.toString('utf8'),
          timedOut: Boolean(stopReason),
          runtimeCrash,
          elapsedSeconds: Math.ceil((Date.now() - startedAt) / 1000),
          termination: { result: stopReason || (runtimeCrash ? 'runtime_crash' : 'exited'), signal, code: status },
        });
      }, reject);
    });
  });
}
function killChildGroup(child, signal) {
  if (!child || typeof child.pid !== 'number') {
    return;
  }
  try {
    process.kill(-child.pid, signal);
  } catch (error) {
    if (error?.code !== 'ESRCH') {
      try { child.kill(signal); } catch {}
    }
  }
}
function configuredSecretValues() {
  const configured = settings.bench_env ?? {};
  const databaseSecretNames = databaseService?.secretEnv || [];
  return Object.entries({ ...process.env, ...configured })
    .filter(([name, value]) => typeof value === 'string' && value.length > 0 && (databaseSecretNames.includes(name) || (/(?:auth|cookie|credential|key|nonce|passw|secret|session|token)/i.test(name) && value.length >= 8)))
    .map(([, value]) => value)
    .sort((left, right) => right.length - left.length);
}
function redactSecrets(text, secretValues = configuredSecretValues()) {
  for (const secret of secretValues) {
    text = text.replaceAll(secret, '[REDACTED]');
  }
  return text;
}

function run(args, timeout) {
  const [command, ...prefix] = wpCodeboxCommand();
  const result = spawnSync(command, [...prefix, ...args], { cwd: componentPath, env: environmentWithoutDatabaseAdministration(), encoding: 'utf8', stdio: 'inherit', timeout, killSignal: 'SIGKILL' });
  if (result.error?.code === 'ETIMEDOUT') result.error.exitCode = 124;
  if (result.error) {
    throw result.error;
  }
  if (result.status !== 0) {
    const error = new Error(`WP Codebox recipe build exited with ${result.status ?? result.signal}`);
    error.exitCode = result.status ?? 1;
    throw error;
  }
}
function prepareSandboxRunner() {
  const setup = process.env.HOMEBOY_WORDPRESS_PHPUNIT_SANDBOX_SETUP;
  if (!setup) {
    return; // Direct adapter invocations already supply their dependency paths.
  }
  const result = spawnSync('bash', [setup, '--prepare-sandbox'], {
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  if (result.error) {
    throw result.error;
  }
  if (result.status === 2) {
    process.exit(2); // Preserve the sandbox preparer's typed setup failure.
  }
  if (result.status !== 0) {
    throw new Error('WP Codebox PHPUnit sandbox setup failed; see the diagnostics above.');
  }
  const separator = result.stdout.indexOf('\n');
  const commandJson = separator < 0 ? '' : result.stdout.slice(0, separator);
  wpCodeboxCommandCache = parseCommandArgv(commandJson);
  if (!wpCodeboxCommandCache) {
    throw new Error('WP Codebox PHPUnit sandbox setup did not return a CLI command.');
  }
  process.env.HOMEBOY_WP_CODEBOX_COMMAND_JSON = commandJson;
  process.env.HOMEBOY_WORDPRESS_DEPENDENCY_PATHS = result.stdout.slice(separator + 1);
}

function wpCodeboxCommand() {
  if (wpCodeboxCommandCache === undefined) {
    wpCodeboxCommandCache = resolveWpCodeboxCommand();
  }
  return wpCodeboxCommandCache;
}

function resolveWpCodeboxCommand() {
  const exported = parseCommandArgv(process.env.HOMEBOY_WP_CODEBOX_COMMAND_JSON);
  if (exported) {
    return exported;
  }

  const library = path.join(scriptDirectory, '../lib/wp-codebox-paths.sh');
  const result = spawnSync('bash', ['-c', `source "$1" && homeboy_wp_codebox_export_command "\${HOMEBOY_SETTINGS_JSON:-}" && printf '%s' "$HOMEBOY_WP_CODEBOX_COMMAND_JSON"`, 'wp-codebox-resolve', library], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] });

  const resolved = result.status === 0 ? parseCommandArgv(result.stdout) : undefined;
  if (!resolved) {
    throw new Error('WP Codebox CLI could not be resolved; see the resolver diagnostics above.');
  }
  return resolved;
}

function parseCommandArgv(value) {
  const parsed = json(value, undefined);
  if (!Array.isArray(parsed) || parsed.length === 0) {
    return undefined;
  }
  if (!parsed.every((entry) => typeof entry === 'string' && entry !== '')) {
    return undefined;
  }
  return parsed;
}

function required(value, name) { if (!value) { throw new Error(`${name} is required`); } return value; }
function resolvePluginSource(componentPath, configuration) {
  const configuredRoot = configuration.wp_codebox_source_root;
  const workTree = configuredRoot ? undefined : gitWorkTreeSource(componentPath);
  const root = configuredRoot || workTree?.root || componentPath;
  const subpath = workTree?.subpath || configuration.wp_codebox_source_subpath || undefined;
  const pluginSourceDirectory = subpath ? path.join(root, subpath) : root;
  if (configuredRoot || workTree) {
    assertPluginSourceDirectory(root, 'wp_codebox_source_root');
    if (subpath) {
      assertPluginSourceDirectory(pluginSourceDirectory, 'wp_codebox_source_root/wp_codebox_source_subpath');
    }
  }
  return { componentPath: workTree ? pluginSourceDirectory : componentPath, root, subpath, pluginSourceDirectory };
}
function gitWorkTreeSource(componentPath) {
  // Git reports the physical work tree path. Use the same spelling for the
  // component so suite paths still translate when invoked via a symlink.
  let resolvedComponent;
  try {
    resolvedComponent = realpathSync(componentPath);
  } catch {
    return undefined;
  }
  const result = spawnSync('git', ['rev-parse', '--show-toplevel'], { cwd: resolvedComponent, encoding: 'utf8' });
  if (result.status !== 0) {
    return undefined;
  }
  const root = result.stdout.replace(/\r?\n$/, '');
  const subpath = path.relative(root, resolvedComponent);
  if (!subpath || subpath === '..' || subpath.startsWith(`..${path.sep}`) || path.isAbsolute(subpath)) {
    return undefined;
  }
  return { root, subpath };
}
function assertPluginSourceDirectory(directory, setting) {
  try {
    if (statSync(directory).isDirectory()) {
      return;
    }
  } catch {
    // A host path may be absent on an offloaded runner.
  }
  throw new Error(`PHPUNIT_SOURCE_DIRECTORY_INVALID: ${setting} resolves to '${directory}', which is not a directory on this runner.`);
}
async function resolveWordPressTopology(configuration, pluginDirectory) {
  const fromEnv = process.env.HOMEBOY_WORDPRESS_MULTISITE;
  if (fromEnv !== undefined && fromEnv !== '') {
    return { multisite: truthy(fromEnv), source: 'environment' };
  }
  if (configuration.wp_codebox_multisite !== undefined) {
    return { multisite: truthy(configuration.wp_codebox_multisite), source: 'setting' };
  }
  return { multisite: await pluginRequiresNetwork(pluginDirectory), source: componentIsTheme ? 'default' : 'plugin-header' };
}
async function pluginRequiresNetwork(pluginDirectory) {
  if (typeof pluginDirectory !== 'string' || pluginDirectory === '') {
    return false;
  }
  let entries;
  try {
    entries = await readdir(pluginDirectory, { withFileTypes: true });
  } catch {
    return false;
  }
  const candidates = entries
    .filter((entry) => entry.isFile() && entry.name.toLowerCase().endsWith('.php'))
    .map((entry) => entry.name);
  for (const candidate of candidates) {
    let header;
    try {
      header = await readFile(path.join(pluginDirectory, candidate), 'utf8');
    } catch {
      continue;
    }
    const block = header.slice(0, 8192);
    if (!/^[\s*#\/]*Plugin Name\s*:/im.test(block)) {
      continue;
    }
    if (/^[\s*#\/]*Network\s*:\s*(true|1|yes|on)\b/im.test(block)) {
      return true;
    }
  }
  return false;
}
function truthy(value) {
  if (typeof value === 'boolean') { return value; }
  if (typeof value === 'number') { return value === 1; }
  if (typeof value !== 'string') { return false; }
  return ['1', 'true', 'yes', 'on'].includes(value.trim().toLowerCase());
}
function parseSettings(value) {
  if (value === undefined || value === '') {
    return {};
  }
  let parsed;
  try {
    parsed = JSON.parse(value);
  } catch {
    throw new Error('HOMEBOY_SETTINGS_JSON must contain a valid JSON object');
  }
  if (!isObject(parsed)) {
    throw new Error('HOMEBOY_SETTINGS_JSON must contain a valid JSON object');
  }
  return parsed;
}
function json(value, fallback) { try { return value ? JSON.parse(value) : fallback; } catch { return fallback; } }
// WP Codebox `runtime.hostProcess` for PHPUnit runs: `shell` (default) lets
// PHP process functions run through the host shell; `none` keeps them sandboxed.
function configuredHostProcess(configuration) {
  const value = configuration.wp_codebox_host_process ?? 'shell';
  if (value !== 'shell' && value !== 'none') {
    throw new Error('wp_codebox_host_process must be "shell" or "none".');
  }
  return value;
}
function clean(value) { return Object.fromEntries(Object.entries(value).filter(([, entry]) => entry !== undefined && entry !== '' && !(Array.isArray(entry) && entry.length === 0))); }
async function dependencyPaths(configuration, primarySources) {
  const configured = Array.isArray(configuration.validation_dependencies) ? configuration.validation_dependencies : [];
  const canonical = (process.env.HOMEBOY_WORDPRESS_DEPENDENCY_PATHS || '').split('\n');
  // The shell resolver owns slug-to-path resolution and exports its final paths
  // here. Settings can still contribute explicit paths when this adapter is run
  // directly, but metadata slugs must not be resolved or rejected a second time.
  const explicit = configured.map((value) => {
    if (typeof value === 'string') { return value; }
    if (isObject(value)) { return value.path || value.local_path || value.source || ''; }
    return '';
  }).filter((value) => path.isAbsolute(value));
  // Preserve explicitly declared paths in recipe provenance while canonicalizing
  // aliases solely for identity and duplicate detection.
  const sources = [...new Set([...explicit, ...canonical].filter((value) => typeof value === 'string' && path.isAbsolute(value)))];
  const resolved = await Promise.all(sources.map(async (source) => {
    try { return { source, canonicalSource: await realpath(source) }; } catch { throw new Error(`Declared WordPress validation dependency sources are unavailable: ${source}`); }
  }));
  const primary = new Set(await Promise.all(primarySources.map(async (source) => {
    try { return await realpath(source); } catch { return path.resolve(source); }
  })));
  const seen = new Set();
  return resolved
    .filter(({ canonicalSource }) => !primary.has(canonicalSource) && !seen.has(canonicalSource) && Boolean(seen.add(canonicalSource)))
    .map(({ source }) => source);
}
// A theme is a directory whose style.css declares `Theme Name:` and that has no
// root PHP file declaring a `Plugin Name:` header.
async function isThemeShapedDirectory(directory) {
  let style;
  try { style = await readFile(path.join(directory, 'style.css'), 'utf8'); } catch { return false; }
  if (!/^[ \t/*#@]*Theme Name\s*:/im.test(style)) {
    return false;
  }
  let entries = [];
  try { entries = await readdir(directory, { withFileTypes: true }); } catch { return true; }
  for (const entry of entries) {
    if (!entry.isFile() || !entry.name.endsWith('.php')) {
      continue;
    }
    try {
      if (/^[ \t/*#@]*Plugin Name\s*:/im.test(await readFile(path.join(directory, entry.name), 'utf8'))) {
        return false;
      }
    } catch {}
  }
  return true;
}
async function themeShapedDependencies(dependencyList) {
  const flags = await Promise.all(dependencyList.map(({ source }) => isThemeShapedDirectory(source)));
  return dependencyList.filter((_, index) => flags[index]);
}
function sandboxPluginDirectory(pluginSlug) {
  return `/wordpress/wp-content/plugins/${pluginSlug}`;
}
// The router publishes the PHPUnit-shaped subset of the changed-file scope.
// Fall back to filtering the raw scope so a directly invoked adapter still
// narrows to the selection instead of silently widening to the full suite.
function phpunitChangedTestFiles() {
  const scoped = process.env.HOMEBOY_WORDPRESS_PHPUNIT_CHANGED_TEST_FILES;
  const raw = scoped === undefined || scoped === '' ? process.env.HOMEBOY_CHANGED_TEST_FILES || '' : scoped;
  const entries = raw.split('\n').map((entry) => entry.trim()).filter(Boolean);
  const phpunitFile = hasPhpunitDeclaration ? /(?:Test\.php|\/test-[^/]*\.php)$/ : /Test\.php$/;
  const selected = entries.filter((entry) => phpunitFile.test(`/${entry}`));
  if (scoped !== undefined && scoped !== '') {
    const rejected = entries.filter((entry) => !selected.includes(entry));
    if (rejected.length > 0) {
      throw new Error(`HOMEBOY_WORDPRESS_PHPUNIT_CHANGED_TEST_FILES contains non-PHPUnit paths: ${rejected.join(', ')}`);
    }
  }
  return [...new Set(selected)];
}
function canonicalMounts(value) {
  return Array.isArray(value) ? value : [];
}
// A relative extra-plugin source is a path inside the component checkout, not
// inside the adapter's temporary working directory.
function canonicalExtraPlugins(value) {
  if (value === undefined) {
    return [];
  }
  if (!Array.isArray(value)) {
    throw new Error('wp_codebox_extra_plugins must be an array');
  }
  return value.map((plugin, index) => {
    if (!isObject(plugin) || typeof plugin.source !== 'string' || plugin.source.trim() === '' || typeof plugin.slug !== 'string' || plugin.slug.trim() === '') {
      throw new Error(`wp_codebox_extra_plugins[${index}] requires non-empty source and slug`);
    }
    return clean({ ...plugin, source: path.resolve(componentPath, plugin.source) });
  });
}
function recipeActivationPlan(bootstrapMode) {
  // Keep the target mounted even when its bootstrap must load it after
  // installing project test stubs. Managed suites still activate it after
  // validation dependencies. sourceRoot bounds readonly symlink resolution.
  const target = {
    role: 'target', source: root, sourceSubpath: subpath, sourceRoot: subpath ? root : undefined,
    slug, activate: bootstrapMode === 'managed',
  };
  const dependencyEntries = dependencies.map(({ source, slug, composer }) => ({ role: 'validation-dependency', source, slug, composer, activate: true }));
  // Dependencies load first for a theme too: core loads functions.php after
  // plugins. Only the plugin entries of the recipe exclude the theme.
  const loadOrder = [...dependencyEntries, target];
  const managedLoadMode = componentIsTheme ? 'theme_activation' : 'recipe_activation';
  return {
    target,
    pluginEntries: componentIsTheme ? dependencyEntries : loadOrder,
    order: loadOrder.filter(({ activate }) => activate).map(({ role, slug }) => ({ role, slug })),
    targetLoadMode: target.activate ? managedLoadMode : 'project_bootstrap',
  };
}
function recipePluginOptions(plan, discover) {
  return {
    ...(componentIsTheme ? { componentType: 'theme', pluginSource: pluginSourceDirectory } : {}),
    extra_plugins: [...plan.pluginEntries.filter(({ role }) => !discover || role === 'target').map(({ role, ...plugin }) => clean(plugin)), ...extraPlugins],
    dependencyMounts: !discover && plan.target.activate ? managedDependencyMounts() : undefined,
  };
}
// The managed PHPUnit bootstrap loads `dependencyMounts` in order and
// activates them before the component, so this list is the bootstrap's load
// and activation plan. Declared must-use extra plugins load first (they shape
// the environment every plugin activates into), then other extra plugins and
// validation dependencies, and the target comes last, matching the recipe
// phase's activation contract. A plugin target stays listed so it is mounted;
// WP Codebox mounts and activates a theme target through `componentType`.
function managedDependencyMounts() {
  const muPlugins = extraPlugins.filter((plugin) => plugin.loadAs === 'mu-plugin');
  const plugins = extraPlugins.filter((plugin) => plugin.loadAs !== 'mu-plugin');
  return [...new Set([
    ...muPlugins.map((plugin) => sandboxPluginDirectory(plugin.slug)),
    ...plugins.map((plugin) => sandboxPluginDirectory(plugin.slug)),
    ...dependencies.map(({ sandboxDirectory }) => sandboxDirectory),
    ...(componentIsTheme ? [] : [componentSandboxDirectory]),
  ])];
}
function managedPreloadFiles(bootstrapMode, preloadFiles, discover) {
  const configured = Array.isArray(preloadFiles) ? preloadFiles : [];
  return !discover && bootstrapMode === 'managed' ? [wpCliBootstrapTarget, ...configured] : configured;
}
// WP Codebox normalizes the changed-file scope and the discovered test files
// against the SAME root, and that root is the PHPUnit test root — not the
// plugin root its parameter name suggests. Its relative-path helper strips that
// root prefix, and its only fallback looks for a literal '/tests/', which a
// component-relative path such as `tests/Unit/FooTest.php` does not contain
// because it has no leading slash.
//
// So a discovered `/wordpress/wp-content/plugins/<slug>/tests/Unit/FooTest.php`
// normalizes to `Unit/FooTest.php` while the requested `tests/Unit/FooTest.php`
// normalizes to itself, and nothing ever matches: `requested=N matched=0` for
// every plugin, on every changed-scope run.
//
// Sending the sandbox-absolute path is the representation that survives, because
// the root prefix strip applies to it whatever the configured test root is.
function resolveChangedTestFileScope(hostRelativeFiles) {
  const mounts = canonicalMounts(settings.wp_codebox_phpunit_mounts)
    .filter((mount) => isObject(mount) && typeof mount.source === 'string' && typeof mount.target === 'string')
    // Longest source first: a nested mount must win over the checkout that
    // contains it.
    .sort((left, right) => right.source.length - left.source.length);

  const sandbox = [];
  const untranslated = [];
  for (const hostRelative of hostRelativeFiles) {
    const sandboxPath = sandboxTestPath(hostRelative, mounts);
    if (sandboxPath === null) {
      // Never drop the entry: an empty scope is WP Codebox's "run everything"
      // signal, and a partial scope would silently skip a selected test.
      // Falling back to the original path keeps it visible to the mismatch
      // diagnosis instead.
      untranslated.push(hostRelative);
      sandbox.push(hostRelative);
      continue;
    }
    sandbox.push(sandboxPath);
  }
  return { hostRelative: hostRelativeFiles, sandbox, untranslated };
}
function sandboxTestPath(hostRelative, mounts) {
  const hostAbsolute = path.resolve(componentPath, hostRelative);
  for (const mount of mounts) {
    const relativeToMount = path.relative(path.resolve(mount.source), hostAbsolute);
    if (relativeToMount !== '' && !relativeToMount.startsWith('..') && !path.isAbsolute(relativeToMount)) {
      return `${mount.target.replace(/\/+$/, '')}/${relativeToMount.split(path.sep).join('/')}`;
    }
  }
  // The plugin mount is implicit: wp_codebox_source_subpath means the component
  // root and the mounted plugin root are not the same directory, so the subpath
  // prefix must come off before the sandbox root goes on.
  const relativeToPlugin = path.relative(pluginSourceDirectory, hostAbsolute);
  if (relativeToPlugin === '' || relativeToPlugin.startsWith('..') || path.isAbsolute(relativeToPlugin)) {
    return null;
  }
  return `${componentSandboxDirectory}/${relativeToPlugin.split(path.sep).join('/')}`;
}
// The suite's declared test membership, read from its own PHPUnit config:
// <file> entries exactly, <directory> entries by containment with their
// suffix/prefix matchers, and <exclude> entries removing files again. This is
// what lets a changed file run in the suites that declare it and in no
// others, instead of in every suite the runner dispatches.
async function readSuiteMembership(suite) {
  const config = suite.config || defaultPhpunitConfig;
  const configPath = config ? path.resolve(pluginSourceDirectory, config) : null;
  let xml = '';
  if (configPath !== null) {
    try {
      xml = await readFile(configPath, 'utf8');
    } catch {}
  }
  if (xml === '') {
    // No config on disk means the runner's own default discovery scans the
    // whole test root, so any routed test file belongs to this suite. A
    // declared-but-unreadable config is a broken declaration nobody can scope
    // against: following the inferSuiteEnvironment precedent, absence of
    // evidence is not membership, so the scope passes through unchanged
    // rather than silently deselecting the suite's tests.
    return { known: false, files: [], directories: [], excludes: [] };
  }
  // PHPUnit resolves config entries relative to the config file's directory.
  const configDirectory = path.dirname(configPath);
  const toComponentRelative = (value) => {
    const trimmed = value.trim().replaceAll('\\', '/');
    if (trimmed === '') {
      return null;
    }
    const resolved = path.isAbsolute(trimmed) ? trimmed : path.resolve(configDirectory, trimmed);
    const relative = path.relative(componentPath, resolved).split(path.sep).join('/');
    return relative === '' || relative.startsWith('..') || path.isAbsolute(relative) ? null : relative;
  };
  const membership = { known: true, files: [], directories: [], excludes: [] };
  for (const match of xml.matchAll(/<(file|directory|exclude)\b([^>]*)>([^<]*)<\/\1>/g)) {
    const entryPath = toComponentRelative(match[3]);
    if (entryPath === null) {
      continue;
    }
    if (match[1] === 'file') {
      membership.files.push(entryPath);
    } else if (match[1] === 'directory') {
      // PHPUnit's <directory> default matcher is the Test.php suffix; an
      // explicit suffix or prefix attribute replaces it.
      membership.directories.push({
        path: entryPath,
        suffix: match[2].match(/\bsuffix\s*=\s*["']([^"']+)["']/i)?.[1] ?? 'Test.php',
        prefix: match[2].match(/\bprefix\s*=\s*["']([^"']+)["']/i)?.[1] ?? '',
      });
    } else {
      membership.excludes.push(entryPath);
    }
  }
  return membership;
}
function suiteDeclaresFile(membership, relativeFile) {
  if (!membership.known) {
    return true;
  }
  const covers = (entry) => relativeFile === entry || relativeFile.startsWith(`${entry}/`);
  if (membership.excludes.some(covers)) {
    return false;
  }
  if (membership.files.some((file) => file === relativeFile)) {
    return true;
  }
  return membership.directories.some((directory) => {
    if (!relativeFile.startsWith(`${directory.path}/`)) {
      return false;
    }
    const base = path.posix.basename(relativeFile);
    return base.startsWith(directory.prefix) && base.endsWith(directory.suffix);
  });
}
function resolveDatabaseService(configuration, environment) {
  const value = configuration.wp_codebox_database_service;
  if (value === undefined || Object.keys(value).length === 0) {
    return undefined;
  }
  const unknownKeys = Object.keys(value).filter((key) => !['provider', 'engine', 'allowed_hosts', 'secret_env'].includes(key));
  if (unknownKeys.length > 0) {
    throw new Error(`wp_codebox_database_service contains unsupported fields: ${unknownKeys.join(', ')}`);
  }
  if (configuration.database_type !== 'mysql') {
    throw new Error('wp_codebox_database_service requires database_type=mysql');
  }
  if (!['docker', 'external', 'native'].includes(value.provider)) {
    throw new Error('wp_codebox_database_service.provider must be docker, external, or native');
  }
  if (value.provider === 'native') {
    const nativeUnknownKeys = Object.keys(value).filter((key) => !['provider', 'engine'].includes(key));
    if (nativeUnknownKeys.length > 0) {
      throw new Error(`wp_codebox_database_service native provider contains unsupported fields: ${nativeUnknownKeys.join(', ')}`);
    }
    if (value.engine !== 'mariadb') {
      throw new Error('wp_codebox_database_service native provider requires engine=mariadb');
    }
    return {
      service: {
        id: 'wordpress-database',
        kind: 'mysql',
        configuration: { provider: 'native', engine: 'mariadb' },
        outputs: { host: 'DB_HOST', port: 'DB_PORT', username: 'DB_USER', password: 'DB_PASSWORD', database: 'DB_NAME' },
      },
      secretEnv: [],
      requiredCapability: NATIVE_MARIADB_CAPABILITY,
    };
  }
  if (value.provider === 'docker') {
    const dockerUnknownKeys = Object.keys(value).filter((key) => !['provider', 'engine'].includes(key));
    if (dockerUnknownKeys.length > 0) {
      throw new Error(`wp_codebox_database_service docker provider contains unsupported fields: ${dockerUnknownKeys.join(', ')}`);
    }
    if (value.engine !== undefined && !['mysql', 'mariadb'].includes(value.engine)) {
      throw new Error('wp_codebox_database_service docker provider requires engine=mysql or mariadb');
    }
    return {
      service: {
        id: 'wordpress-database',
        kind: 'mysql',
        configuration: { provider: 'docker', ...(value.engine ? { engine: value.engine } : {}) },
        outputs: { host: 'DB_HOST', port: 'DB_PORT', username: 'DB_USER', password: 'DB_PASSWORD', database: 'DB_NAME' },
      },
      secretEnv: [],
    };
  }
  if (value.engine !== undefined && !['mysql', 'mariadb'].includes(value.engine)) {
    throw new Error('wp_codebox_database_service.engine must be mysql or mariadb');
  }
  if (!Array.isArray(value.allowed_hosts) || value.allowed_hosts.length === 0 || !value.allowed_hosts.every((host) => typeof host === 'string' && /^[a-z0-9.-]+(?::\d+)?$/i.test(host))) {
    throw new Error('wp_codebox_database_service.allowed_hosts must contain hostnames with optional ports');
  }
  if (!isObject(value.secret_env)) {
    throw new Error('wp_codebox_database_service.secret_env must contain provider secret environment references');
  }
  const unknownSecretFields = Object.keys(value.secret_env).filter((key) => !['host', 'port', 'username', 'password'].includes(key));
  if (unknownSecretFields.length > 0) {
    throw new Error(`wp_codebox_database_service.secret_env contains unsupported fields: ${unknownSecretFields.join(', ')}`);
  }
  const requiredSecretFields = ['host', 'username', 'password'];
  const missingSecretFields = requiredSecretFields.filter((field) => value.secret_env[field] === undefined);
  if (missingSecretFields.length > 0) {
    throw new Error(`wp_codebox_database_service.secret_env is missing required references: ${missingSecretFields.join(', ')}`);
  }
  for (const [field, name] of Object.entries(value.secret_env)) {
    if (typeof name !== 'string' || !/^[A-Z_][A-Z0-9_]*$/.test(name)) {
      throw new Error('wp_codebox_database_service.secret_env must map provider fields to environment variable names');
    }
    if (typeof environment[name] !== 'string' || (field !== 'password' && environment[name].trim() === '')) {
      throw new Error(`wp_codebox_database_service secret environment variable is unavailable: ${name}. Export the configured variable, or refresh the installed WordPress extension/rig package with homeboy init; inspect the active install with homeboy extension show wordpress and readlink ~/.config/homeboy/extensions/wordpress.`);
    }
  }
  const secretEnv = [...new Set(Object.values(value.secret_env))];
  const allowedHosts = [...new Set(value.allowed_hosts.map((host) => host.toLowerCase()))];
  const benchEnv = configuration.bench_env ?? {};
  const collisions = secretEnv.filter((name) => Object.hasOwn(benchEnv, name));
  if (collisions.length > 0) {
    throw new Error(`bench_env must not expose database service administration environment: ${collisions.join(', ')}`);
  }
  return {
    service: {
      id: 'wordpress-database',
      kind: 'mysql',
      configuration: {
        provider: value.provider,
        externalService: 'wordpress-database-administration',
        ...(value.engine ? { engine: value.engine } : {}),
        hostEnv: value.secret_env.host,
        ...(value.secret_env.port ? { portEnv: value.secret_env.port } : {}),
        usernameEnv: value.secret_env.username,
        passwordEnv: value.secret_env.password,
      },
      outputs: { host: 'DB_HOST', port: 'DB_PORT', username: 'DB_USER', password: 'DB_PASSWORD', database: 'DB_NAME' },
    },
    secretEnv,
    boundary: {
      id: 'wordpress-database-administration',
      environment: 'external',
      allowedHosts,
      writes: 'allowed-with-approval',
    },
    policy: {
      network: { allowHosts: allowedHosts },
      filesystem: 'readwrite-mounts',
      commands: ['inspect-mounted-inputs', 'wordpress.run-php', 'wordpress.phpunit'],
      secrets: 'connector-scoped',
      approvals: 'on-write',
    },
  };
}
// The probe collapses every internal failure to a single status/reason pair
// (the underlying error is deliberately swallowed upstream), so an unready host
// is otherwise undiagnosable from CI logs alone. Dump the environment facts the
// known failure modes depend on: temp-root identity and device (mount/realpath
// mismatches), hard rlimits (prlimit cannot raise a lowered hard limit), FUSE
// device access, process identity, and the projected probe socket path (AF_UNIX
// binds fail past 108 bytes, and the probe nests
// wp-codebox-mariadb-XXXXXX/storage/runtime/server.sock under realpath(TMPDIR)).
// Every line is labeled for grep; nothing here reads secret material.
function nativeMariaDbDiagnostics(descriptor) {
  const label = 'native-mariadb-diagnostic:';
  const lines = [];
  const safe = (value) => JSON.stringify(value ?? null);
  try {
    lines.push(`${label} runtimeServices=${safe(descriptor?.runtimeServices)}`);
    lines.push(`${label} TMPDIR=${safe(process.env.TMPDIR)} HOMEBOY_RUNTIME_TMPDIR=${safe(process.env.HOMEBOY_RUNTIME_TMPDIR)}`);
    const effectiveTmp = tmpdir();
    let resolvedTmp = effectiveTmp;
    try {
      resolvedTmp = realpathSync(effectiveTmp);
    } catch {}
    lines.push(`${label} os.tmpdir()=${effectiveTmp} realpath=${resolvedTmp}`);
    try {
      const stats = statfsSync(resolvedTmp);
      lines.push(`${label} tmpdir statfs type=0x${stats.type.toString(16)} bsize=${stats.bsize} blocks=${stats.blocks} bavail=${stats.bavail}`);
    } catch {}
    const probeRoot = path.join(resolvedTmp, 'wp-codebox-mariadb-XXXXXX');
    const socketPath = path.join(probeRoot, 'storage', 'runtime', 'server.sock');
    const overflow = socketPath.length > 107 ? ' EXCEEDS the AF_UNIX 108-byte path limit' : ' (within the AF_UNIX 108-byte path limit)';
    lines.push(`${label} projected probe root=${probeRoot}`);
    lines.push(`${label} projected mariadb socket path length=${socketPath.length} path=${socketPath}${overflow}`);
    try {
      const limits = spawnSync('prlimit', ['--pid', String(process.pid)], { encoding: 'utf8', timeout: 5000 });
      if (!limits.error && typeof limits.stdout === 'string') {
        for (const line of limits.stdout.split('\n')) {
          if (line.trim() !== '') {
            lines.push(`${label} prlimit ${line.trim()}`);
          }
        }
      }
    } catch {}
    let fuse = 'absent';
    try {
      // accessSync takes a bitmask of access flags.
      // eslint-disable-next-line no-bitwise
      accessSync('/dev/fuse', constants.R_OK | constants.W_OK);
      fuse = 'present rw';
    } catch {
      try {
        statSync('/dev/fuse');
        fuse = 'present not-rw';
      } catch {}
    }
    lines.push(`${label} /dev/fuse ${fuse}`);
    lines.push(`${label} uid=${process.getuid?.()} euid=${process.geteuid?.()} gid=${process.getgid?.()} egid=${process.getegid?.()}`);
  } catch {
    lines.push(`${label} diagnostic collection failed`);
  }
  return lines.join('\n');
}
// An older WP Codebox ignores `componentType` and would test the theme as a
// plugin, so require the command argument that implements it.
function requireThemeComponentSupport(version) {
  const [command, ...prefix] = wpCodeboxCommand();
  const result = spawnSync(command, [...prefix, 'commands', '--json'], {
    cwd: componentPath,
    env: environmentWithoutDatabaseAdministration(),
    encoding: 'utf8',
    maxBuffer: 64 * 1024 * 1024,
  });
  const catalog = result.status === 0 ? json(result.stdout, null) : null;
  if (!Array.isArray(catalog?.commands)) {
    const reason = result.error?.message || (result.stderr || '').trim().slice(0, 500) || `exit ${result.status}, no command catalog`;
    throw new Error(`WP_CODEBOX_THEME_SUPPORT_UNKNOWN: could not read "wp-codebox commands --json" to check that WP Codebox ${version} can test the theme '${slug}': ${reason}`);
  }
  const phpunit = catalog.commands.find((entry) => entry?.id === 'wordpress.phpunit');
  if (!phpunit?.acceptedArgs?.some((argument) => argument?.name === 'component-type')) {
    throw new Error(`WP_CODEBOX_THEME_UNSUPPORTED: '${slug}' is a WordPress theme, and WP Codebox ${version} (${command} ${prefix.join(' ')}) cannot run a theme's PHPUnit suite: its wordpress.phpunit command has no component-type argument. Theme runs need WP Codebox ${themeMinimumVersion} or newer; select one with the wp_codebox_bin setting or HOMEBOY_WP_CODEBOX_BIN.`);
  }
}
function requireDatabaseServiceCapability(service) {
  if (!service?.requiredCapability) {
    return;
  }
  const [command, ...prefix] = wpCodeboxCommand();
  const result = spawnSync(command, [...prefix, 'runtime', 'descriptor', '--json'], {
    cwd: componentPath,
    env: environmentWithoutDatabaseAdministration(),
    encoding: 'utf8',
  });
  let descriptor;
  try {
    descriptor = result.status === 0 ? JSON.parse(result.stdout) : null;
  } catch {
    descriptor = null;
  }
  // Two distinct signals: the contract manifest's runtimeServices.packageCapabilities
  // lists what this WP Codebox package can provide at all, while the top-level
  // descriptor.capabilities only includes the native service once the host's
  // containment tools are verified ready (descriptor.runtimeServices.nativeMariaDb).
  const runtimeServices = descriptor?.contractManifest?.capabilities?.runtimeServices;
  const packageSupportsService = runtimeServices?.schema === RUNTIME_SERVICE_CAPABILITIES_SCHEMA
    && Array.isArray(runtimeServices.packageCapabilities)
    && runtimeServices.packageCapabilities.includes(service.requiredCapability);
  if (descriptor?.schema !== 'wp-codebox/runtime-descriptor/v1' || !packageSupportsService) {
    throw new Error('WP Codebox runtime does not advertise the required native MariaDB service capability');
  }
  if (!Array.isArray(descriptor.capabilities) || !descriptor.capabilities.includes(service.requiredCapability)) {
    process.stderr.write(`${nativeMariaDbDiagnostics(descriptor)}\n`);
    const readiness = descriptor?.runtimeServices?.nativeMariaDb;
    const detail = readiness?.reason ? ` (${readiness.status}: ${readiness.reason})` : '';
    throw new Error(`WP Codebox native MariaDB service is not ready on this host${detail}`);
  }
}
function isObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}
function declaredDatabaseAdministrationEnvironmentNames(configuration) {
  const secretEnv = configuration?.wp_codebox_database_service?.secret_env;
  return isObject(secretEnv) ? Object.values(secretEnv).filter((name) => typeof name === 'string') : [];
}
function environmentWithoutDatabaseAdministration(secretNames = databaseService?.secretEnv || []) {
  const environment = { ...process.env };
  for (const name of secretNames) {
    delete environment[name];
  }
  return environment;
}
async function applyDatabaseServiceAuthorization(target) {
  if (!databaseService?.boundary) {
    return;
  }
  let recipe;
  try {
    recipe = JSON.parse(await readFile(target, 'utf8'));
  } catch {
    throw new Error('WP Codebox produced an invalid PHPUnit recipe');
  }
  if (!isObject(recipe) || !isObject(recipe.inputs) || !Array.isArray(recipe.inputs.services)) {
    throw new Error('WP Codebox PHPUnit recipe omitted configured runtime services');
  }
  const service = recipe.inputs.services.find((candidate) => candidate?.id === databaseService.service.id);
  if (!isObject(service) || !isObject(service.configuration)) {
    throw new Error('WP Codebox PHPUnit recipe omitted the configured database service');
  }
  service.configuration.externalService = databaseService.boundary.id;
  const boundaries = Array.isArray(recipe.inputs.externalServices) ? recipe.inputs.externalServices : [];
  recipe.inputs.externalServices = [...boundaries.filter((boundary) => boundary?.id !== databaseService.boundary.id), databaseService.boundary];
  await writeFile(target, `${JSON.stringify(recipe)}\n`);
}
function runPrepareSteps(steps, sourceRoot) {
  if (!Array.isArray(steps)) {
    return;
  }
  // Prepare steps (e.g. `npm run build`) must see built local workspace
  // dependencies, not unbuilt `file:` links (homeboy#18302).
  applyLocalWorkspaceDependenciesBeforePrepare({ settings, steps, consumerDirectory: sourceRoot, env: environmentWithoutDatabaseAdministration() });
  for (const step of steps) {
    if (!step || typeof step.command !== 'string' || step.command.trim() === '') {
      throw new Error('wp_codebox_prepare_steps entries require a non-empty command');
    }
    const args = Array.isArray(step.args) && step.args.every((value) => typeof value === 'string') ? step.args : [];
    const cwd = path.resolve(sourceRoot, typeof step.cwd === 'string' ? step.cwd : '.');
    const relative = path.relative(sourceRoot, cwd);
    if (relative.startsWith('..') || path.isAbsolute(relative)) {
      throw new Error(`wp_codebox_prepare_steps cwd escapes the source root: ${step.cwd}`);
    }
    const result = spawnSync(step.command, args, { cwd, env: environmentWithoutDatabaseAdministration(), encoding: 'utf8', stdio: 'inherit' });
    if (result.error) {
      throw result.error;
    }
    if (result.status !== 0) {
      throw new Error(`wp_codebox_prepare_steps command failed (${step.command}, exit ${result.status ?? 1})`);
    }
  }
}
async function requireHarness(source) {
  try {
    await Promise.all([
      access(path.join(source, 'autoload.php')),
      access(path.join(source, 'wp-phpunit', 'wp-phpunit')),
    ]);
  } catch {
    throw new Error(`WP Codebox PHPUnit harness is required at ${source}. Run composer install in ${extensionRoot}.`);
  }
}
async function preparePhpunitArtifacts(artifactRoot, execution, suite, plan, expectedFiles) {
  // A crashed workload may never write a runtime pointer. Preserve the
  // captured output at the stable artifact root in that case.
  const pointer = json(await readFile(path.join(artifactRoot, 'latest-runtime.json'), 'utf8').catch(() => ''), null);
  const runtime = pointer?.paths?.runtimeDirectory;
  const hasRuntime = typeof runtime === 'string' && /^runtime-[A-Za-z0-9][A-Za-z0-9-]*$/.test(runtime);
  const directory = hasRuntime ? path.join(artifactRoot, runtime) : artifactRoot;
  const services = hasRuntime && Array.isArray(pointer.managedRuntimeServices) ? pointer.managedRuntimeServices : [];
  return { directory, ...await preservePhpunitOutput(directory, execution, services, suite, plan, expectedFiles) };
}
async function publishPhpunitArtifacts(artifactDirectory) {
  const invocationArtifacts = process.env.HOMEBOY_INVOCATION_ARTIFACT_DIR;
  if (!invocationArtifacts) {
    return { directory: artifactDirectory, failuresPath: '' };
  }

  const controllerRunDirectory = process.env.HOMEBOY_RUN_DIR;
  const publishedDirectory = path.join(invocationArtifacts, 'wp-codebox-phpunit');
  const publishedFilesDirectory = path.join(publishedDirectory, 'files');
  const files = [
    { name: 'test-results.json', kind: 'test-results', role: 'structured-test-results', semantic_key: 'test_results', content_type: 'application/json', copy: true },
    { name: 'phpunit-output.log', kind: 'phpunit-output', role: 'raw-test-output', semantic_key: 'phpunit_output', content_type: 'text/plain', copy: true },
    { name: 'phpunit-execution-diagnosis.json', kind: 'phpunit-execution-diagnosis', role: 'test-execution-diagnosis', semantic_key: 'phpunit_execution_diagnosis', content_type: 'application/json', copy: true },
    { name: 'recipe-run-steps.json', kind: 'recipe-run-steps', role: 'recipe-run-step-ledger', semantic_key: 'recipe_run_steps', content_type: 'application/json', copy: true },
    { name: 'test-failures.json', kind: 'test-failures', role: 'structured-test-failures', semantic_key: 'test_failures', content_type: 'application/json' },
  ];
  for (const file of [
    { name: 'wp-codebox-timeout-diagnostics.json', kind: 'wp-codebox-timeout-diagnostics', role: 'timeout-diagnostics', semantic_key: 'timeout_diagnostics', content_type: 'application/json', copy: true },
    { name: 'recipe-run.json', kind: 'recipe-run-payload', role: 'raw-recipe-run-payload', semantic_key: 'recipe_run_payload', content_type: 'application/json', copy: true },
  ]) {
    try {
      await access(path.join(artifactDirectory, 'files', file.name));
      files.push(file);
    } catch {}
  }
  await withInvocationArtifactLock(invocationArtifacts, async () => {
    await assertDirectoryTree(invocationArtifacts, ['wp-codebox-phpunit', 'files']);
    await assertDirectoryTree(artifactDirectory, ['files']);
    for (const file of files.filter((entry) => entry.copy)) {
      await atomicCopy(path.join(artifactDirectory, 'files', file.name), path.join(publishedFilesDirectory, file.name));
    }
    // artifact://files locators resolve from HOMEBOY_RUN_DIR, not from the
    // invocation tree that Homeboy preserves after the extension exits.
    if (controllerRunDirectory) {
      await assertDirectoryTree(controllerRunDirectory, ['files']);
      for (const file of files.filter((entry) => entry.copy)) {
        await atomicCopy(path.join(publishedFilesDirectory, file.name), path.join(controllerRunDirectory, 'files', file.name));
      }
    }
    // The parser replaces this valid fallback atomically. Its registration and
    // aggregate counts survive a parser crash without poisoning Homeboy's sidecar.
    await atomicWrite(
      path.join(publishedFilesDirectory, 'test-failures.json'),
      await fallbackTestFailures(publishedFilesDirectory),
    );
    await registerInvocationArtifacts(invocationArtifacts, files.map(({ copy, ...file }) => ({
      ...file,
      path: path.join('wp-codebox-phpunit', 'files', file.name).replaceAll(path.sep, '/'),
    })));
  });
  return { directory: publishedDirectory, failuresPath: path.join(publishedFilesDirectory, 'test-failures.json') };
}
async function parsePublishedArtifacts(published) {
  if (process.env.HOMEBOY_TEST_RESULTS_FILE) {
    const destination = process.env.HOMEBOY_TEST_RESULTS_FILE;
    const scratch = `${destination}.${process.pid}.suite`;
    process.env.HOMEBOY_TEST_RESULTS_FILE = scratch;
    try {
      runScript('parse-test-results.sh', [published.directory]);
      await recordSuiteResults(await readPhpunitSuiteResults(scratch));
    } finally {
      process.env.HOMEBOY_TEST_RESULTS_FILE = destination;
      await unlink(scratch).catch(() => {});
    }
  }
  if (process.env.HOMEBOY_TEST_FAILURES_FILE || published.failuresPath) {
    const requestedFailuresPath = process.env.HOMEBOY_TEST_FAILURES_FILE;
    // The parser always writes a scratch file. Core's failures sidecar is
    // shared by the whole invocation: standalone PHP smokes and earlier suites
    // have already recorded failures there, so this run's records are merged
    // into it rather than written over it (Extra-Chill/homeboy#18516).
    const parseTarget = published.failuresPath || requestedFailuresPath;
    const temporaryFailuresPath = `${parseTarget}.${process.pid}.parse`;
    process.env.HOMEBOY_TEST_FAILURES_FILE = temporaryFailuresPath;
    try {
      runScript('parse-test-failures.sh', [published.directory, componentPath]);
      if (published.failuresPath) {
        await withInvocationArtifactLock(process.env.HOMEBOY_INVOCATION_ARTIFACT_DIR, async () => {
          await assertDirectoryTree(process.env.HOMEBOY_INVOCATION_ARTIFACT_DIR, ['wp-codebox-phpunit', 'files']);
          await atomicCopy(temporaryFailuresPath, published.failuresPath);
        });
      }
      if (requestedFailuresPath) {
        await mergeTestFailuresInto(requestedFailuresPath, published.failuresPath || temporaryFailuresPath);
      }
    } catch (error) {
      if (published.failuresPath) {
        const fallback = await fallbackTestFailures(path.dirname(published.failuresPath), error);
        await withInvocationArtifactLock(process.env.HOMEBOY_INVOCATION_ARTIFACT_DIR, async () => {
          await assertDirectoryTree(process.env.HOMEBOY_INVOCATION_ARTIFACT_DIR, ['wp-codebox-phpunit', 'files']);
          await atomicWrite(published.failuresPath, fallback);
        });
        if (requestedFailuresPath && requestedFailuresPath !== published.failuresPath) {
          await mergeTestFailuresInto(requestedFailuresPath, published.failuresPath);
        }
      }
      throw error;
    } finally {
      await unlink(temporaryFailuresPath).catch(() => {});
      if (requestedFailuresPath) {
        process.env.HOMEBOY_TEST_FAILURES_FILE = requestedFailuresPath;
      } else {
        delete process.env.HOMEBOY_TEST_FAILURES_FILE;
      }
    }
  }
}
// Failure records already in a sidecar: core's seeded array, records appended
// by the sidecar writer, or an earlier suite's parser envelope.
function failureRecords(payload) {
  if (Array.isArray(payload)) { return payload; }
  if (isObject(payload) && Array.isArray(payload.failures)) { return payload.failures; }
  return [];
}
function failureRecordKey(record) {
  return isObject(record) && typeof record.fingerprint === 'string' && record.fingerprint !== ''
    ? `fingerprint:${record.fingerprint}`
    : `record:${JSON.stringify(record)}`;
}
// Merge one parser envelope into the invocation's failures sidecar, keeping
// every record already there. Envelope counts accumulate across suites so the
// sidecar still describes everything recorded into it.
async function mergeTestFailuresInto(target, sourcePath) {
  if (path.resolve(target) === path.resolve(sourcePath)) { return; }
  const parsed = json(await readFile(sourcePath, 'utf8').catch(() => ''), null);
  if (parsed === null) { return; }
  await assertRegularOrMissing(target);
  const existing = json(await readFile(target, 'utf8').catch(() => ''), null);
  const seen = new Set();
  const failures = [];
  for (const record of [...failureRecords(existing), ...failureRecords(parsed)]) {
    const key = failureRecordKey(record);
    if (seen.has(key)) { continue; }
    seen.add(key);
    failures.push(record);
  }
  let merged = failures;
  if (isObject(parsed)) {
    merged = { ...parsed, failures };
    if (isObject(existing)) {
      for (const field of ['total', 'passed']) {
        merged[field] = (Number(existing[field]) || 0) + (Number(parsed[field]) || 0);
      }
      if (isObject(existing.metadata) && isObject(parsed.metadata)) {
        merged.metadata = { ...parsed.metadata };
        for (const [field, value] of Object.entries(existing.metadata)) {
          if (typeof value === 'number' && typeof parsed.metadata[field] === 'number') {
            merged.metadata[field] = value + parsed.metadata[field];
          }
        }
      }
    }
  }
  await atomicWrite(target, `${JSON.stringify(merged, null, 2)}\n`);
}
async function fallbackTestFailures(publishedFilesDirectory, error = null) {
  let summary = {};
  try {
    const results = JSON.parse(await readFile(path.join(publishedFilesDirectory, 'test-results.json'), 'utf8'));
    summary = isObject(results?.summary) ? results.summary : {};
  } catch {}

  const failures = [];
  if (error) {
    const testId = 'wp-codebox-phpunit-failure-parser';
    const errorType = 'WPCodeboxFailureParserError';
    const message = `Unable to parse preserved WP Codebox PHPUnit failure evidence: ${error.message}`;
    failures.push({
      test_name: testId,
      test_file: null,
      error_type: errorType,
      message,
      source_file: null,
      source_line: 0,
      test_id: testId,
      suite: 'wp-codebox-harness',
      file: null,
      line: 0,
      failure_type: errorType,
      fingerprint: createHash('sha256').update(`${testId}|${errorType}|${message}`).digest('hex'),
      stdout_excerpt: '',
      stderr_excerpt: '',
    });
  }

  return `${JSON.stringify({
    failures,
    total: Number(summary.total) || 0,
    passed: Number(summary.passed) || 0,
    metadata: {
      assertions: 0,
      failures: Number(summary.failed) || 0,
      errors: 0,
      skipped: Number(summary.skipped) || 0,
    },
  }, null, 2)}\n`;
}
async function registerInvocationArtifacts(invocationRoot, publishedArtifacts) {
  const manifestPath = path.join(invocationRoot, 'homeboy-artifact-manifest.json');
  await assertRegularOrMissing(manifestPath);
  let manifest = { schema: 'homeboy/artifact-manifest/v1', artifacts: [] };
  try {
    manifest = JSON.parse(await readFile(manifestPath, 'utf8'));
  } catch (error) {
    if (error.code !== 'ENOENT') { throw error; }
  }
  if (!isObject(manifest) || manifest.schema !== 'homeboy/artifact-manifest/v1' || (Object.hasOwn(manifest, 'artifacts') && !Array.isArray(manifest.artifacts))) {
    throw new Error('HOMEBOY_INVOCATION_ARTIFACT_DIR contains an invalid artifact manifest');
  }
  const existing = Array.isArray(manifest.artifacts) ? manifest.artifacts : [];
  manifest.artifacts = [
    ...existing.filter((entry) => !publishedArtifacts.some((artifact) => artifact.path === entry?.path)),
    ...publishedArtifacts.map(({ name, ...artifact }) => ({ id: name, label: name, ...artifact })),
  ];
  await atomicWrite(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);
}
async function withInvocationArtifactLock(invocationRoot, action) {
  await assertDirectoryTree(invocationRoot, []);
  const lockPath = path.join(invocationRoot, '.wp-codebox-phpunit-publication.lock');
  let lease;
  for (let attempt = 0; attempt < 100; attempt += 1) {
    try {
      const startToken = await processStartToken(process.pid);
      if (!startToken) { throw new Error('Cannot establish WP Codebox publication lock process identity'); }
      await mkdir(lockPath, { mode: 0o700 });
      const metadata = { schema: 'homeboy/wp-codebox-publication-lease/v1', pid: process.pid, hostname: hostname(), start_token: startToken, acquired_at: new Date().toISOString(), token: `${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}` };
      await atomicWrite(path.join(lockPath, 'owner.json'), `${JSON.stringify(metadata)}\n`);
      const readyFile = process.env.HOMEBOY_WP_CODEBOX_PUBLICATION_LOCK_READY_FILE;
      if (readyFile) { await atomicWrite(readyFile, `${JSON.stringify(metadata)}\n`); }
      const holdMilliseconds = Number(process.env.HOMEBOY_WP_CODEBOX_PUBLICATION_LOCK_HOLD_MS || 0);
      if (Number.isFinite(holdMilliseconds) && holdMilliseconds > 0) { await new Promise((resolve) => setTimeout(resolve, holdMilliseconds)); }
      lease = { path: lockPath, token: metadata.token };
      break;
    } catch (error) {
      if (error.code !== 'EEXIST') { throw error; }
      const reclaimed = await reclaimDeadInvocationArtifactLock(lockPath);
      if (reclaimed) { continue; }
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
  }
  if (!lease) { throw new Error('Timed out waiting to publish WP Codebox test artifacts'); }
  try {
    return await action();
  } finally {
    const metadata = await readInvocationArtifactLease(path.join(lease.path, 'owner.json'));
    if (metadata?.token === lease.token) {
      await rm(lease.path, { recursive: true, force: true });
    }
  }
}
async function reclaimDeadInvocationArtifactLock(lockPath) {
  let stat;
  try { stat = await lstat(lockPath); } catch (error) {
    if (error.code === 'ENOENT') { return true; }
    throw error;
  }
  if (!stat.isDirectory() || stat.isSymbolicLink()) {
    throw new Error('WP Codebox publication lock has unknown ownership');
  }
  const metadata = await readInvocationArtifactLease(path.join(lockPath, 'owner.json'));
  // A contender can observe the directory between atomic mkdir acquisition and
  // atomic owner metadata publication. Wait out that short setup window; a
  // crashed owner without a lease remains fail-closed when the bounded wait ends.
  if (!metadata) { return false; }
  const liveness = await invocationArtifactLeaseLiveness(metadata);
  if (liveness === 'live') { return false; }
  if (liveness !== 'dead') { throw new Error('WP Codebox publication lock has unknown ownership'); }

  const quarantine = `${lockPath}.reclaimed-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
  try {
    await rename(lockPath, quarantine);
  } catch (error) {
    if (error.code === 'ENOENT' || error.code === 'EEXIST') { return true; }
    throw error;
  }
  const quarantinedMetadata = await readInvocationArtifactLease(path.join(quarantine, 'owner.json'));
  if (await invocationArtifactLeaseLiveness(quarantinedMetadata) !== 'dead') {
    throw new Error('WP Codebox publication lock ownership changed during reclaim');
  }
  await rm(quarantine, { recursive: true, force: true });
  return true;
}
async function readInvocationArtifactLease(leasePath) {
  try {
    await assertRegularOrMissing(leasePath);
    const metadata = JSON.parse(await readFile(leasePath, 'utf8'));
    return isObject(metadata) && metadata.schema === 'homeboy/wp-codebox-publication-lease/v1' && Number.isInteger(metadata.pid) && metadata.pid > 0 && typeof metadata.hostname === 'string' && metadata.hostname !== '' && typeof metadata.start_token === 'string' && metadata.start_token !== '' && typeof metadata.token === 'string' && metadata.token !== '' ? metadata : null;
  } catch {
    return null;
  }
}
async function invocationArtifactLeaseLiveness(metadata) {
  if (!metadata || metadata.hostname !== hostname()) { return 'unknown'; }
  try {
    process.kill(metadata.pid, 0);
  } catch (error) {
    if (error.code === 'ESRCH') { return 'dead'; }
    return 'unknown';
  }
  const startToken = await processStartToken(metadata.pid);
  if (!startToken) { return 'unknown'; }
  return startToken === metadata.start_token ? 'live' : 'dead';
}
async function processStartToken(pid) {
  if (process.platform === 'linux') {
    try {
      const stat = await readFile(`/proc/${pid}/stat`, 'utf8');
      const close = stat.lastIndexOf(')');
      const fields = close === -1 ? [] : stat.slice(close + 1).trim().split(/\s+/);
      const startTime = fields[19];
      if (/^\d+$/.test(startTime || '')) { return `linux:${startTime}`; }
    } catch {}
  }
  if (['darwin', 'linux', 'freebsd'].includes(process.platform)) {
    const result = spawnSync('ps', ['-o', 'lstart=', '-p', String(pid)], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'], timeout: 1000 });
    const startTime = result.status === 0 ? result.stdout.trim().replace(/\s+/g, ' ') : '';
    if (startTime) { return `ps:${startTime}`; }
  }
  return '';
}
async function assertDirectoryTree(directoryRoot, segments) {
  const rootStat = await lstat(directoryRoot);
  if (!rootStat.isDirectory() || rootStat.isSymbolicLink()) {
    throw new Error(`WP Codebox artifact directory must be a non-symlink directory: ${directoryRoot}`);
  }
  const canonicalRoot = await realpath(directoryRoot);
  let current = directoryRoot;
  for (const segment of segments) {
    current = path.join(current, segment);
    try {
      const stat = await lstat(current);
      if (!stat.isDirectory() || stat.isSymbolicLink()) { throw new Error(`WP Codebox artifact directory contains a symlink or non-directory: ${current}`); }
    } catch (error) {
      if (error.code !== 'ENOENT') { throw error; }
      await mkdir(current);
    }
    const canonicalCurrent = await realpath(current);
    if (canonicalCurrent !== canonicalRoot && !canonicalCurrent.startsWith(`${canonicalRoot}${path.sep}`)) {
      throw new Error(`WP Codebox artifact directory escapes its invocation root: ${current}`);
    }
  }
}
async function assertRegularOrMissing(target) {
  try {
    const stat = await lstat(target);
    if (!stat.isFile() || stat.isSymbolicLink()) { throw new Error(`WP Codebox artifact target must be a non-symlink file: ${target}`); }
  } catch (error) {
    if (error.code !== 'ENOENT') { throw error; }
  }
}
async function atomicCopy(source, target) {
  await assertRegularOrMissing(source);
  await assertRegularOrMissing(target);
  const temporary = `${target}.${process.pid}.${Date.now()}.tmp`;
  await copyFile(source, temporary);
  await rename(temporary, target);
}
async function atomicWrite(target, content) {
  await assertRegularOrMissing(target);
  const temporary = `${target}.${process.pid}.${Date.now()}.tmp`;
  await writeFile(temporary, content);
  await rename(temporary, target);
}
async function preservePhpunitOutput(artifactDirectory, execution, managedRuntimeServices, suite, plan, expectedFiles) {
  const filesDirectory = path.join(artifactDirectory, 'files');
  const logsDirectory = path.join(artifactDirectory, 'logs');
  const testResultsPath = path.join(filesDirectory, 'test-results.json');
  const phpunitOutputPath = path.join(filesDirectory, 'phpunit-output.log');
  const recipeRunStepsPath = path.join(filesDirectory, 'recipe-run-steps.json');
  const managedRuntimeServicesPath = path.join(filesDirectory, 'managed-runtime-services.json');
  await mkdir(filesDirectory, { recursive: true });
  await mkdir(logsDirectory, { recursive: true });
  await copyFile(execution.stdoutPath, path.join(logsDirectory, 'recipe-run.stdout.log'));
  await copyFile(execution.stderrPath, path.join(logsDirectory, 'recipe-run.stderr.log'));

  const stdoutInput = execution.timedOut ? { text: execution.stdoutPreview || (await readBoundedText(execution.stdoutPath)).text, truncated: true } : { text: await readFile(execution.stdoutPath, 'utf8'), truncated: false };
  const stderrInput = execution.timedOut ? await readBoundedText(execution.stderrPath) : { text: await readFile(execution.stderrPath, 'utf8'), truncated: false };
  const stdout = stdoutInput.text;
  const stderr = stderrInput.text;
  let preservedOutput = '';
  try { preservedOutput = execution.timedOut ? (await readBoundedText(phpunitOutputPath)).text : await readFile(phpunitOutputPath, 'utf8'); } catch {}
  // The recipe-run JSON payload carries the step ledger the raw log concatenation
  // discards. Preserve it as first-class structured evidence so a run that never
  // reaches the PHPUnit step still names the stage that stopped it.
  const recipeRun = execution.timedOut
    ? { ...recipeRunProjection(stdout), payload: null, phpunitIndexes: [], parse_status: 'bounded_timeout_projection' }
    : parseRecipeRunPayload(stdout, stderr);
  const recipeRunSteps = buildRecipeRunStepsLedger(recipeRun);
  await writeFile(recipeRunStepsPath, `${JSON.stringify(recipeRunSteps, null, 2)}\n`);
  const timeoutEvidence = execution.timedOut ? wpCodeboxTimeoutDiagnostics({
    phase: 'wp-codebox-phpunit-recipe-run',
    elapsedSeconds: execution.elapsedSeconds,
    budgetSeconds: phpunitTimeoutSeconds,
    selected: [selectedTestFile, ...changedTestFiles].filter(Boolean),
    termination: execution.termination,
    artifacts: [
      'artifact://files/recipe-run.json',
      'artifact://files/recipe-run-steps.json',
      'artifact://files/phpunit-output.log',
    ],
    payload: recipeRun,
    stderr,
    runtimeCrash: execution.runtimeCrash,
    secretValues: configuredSecretValues(),
  }) : null;
  if (timeoutEvidence) {
    await atomicCopy(execution.stdoutPath, path.join(filesDirectory, 'recipe-run.json'));
    await writeFile(path.join(filesDirectory, 'wp-codebox-timeout-diagnostics.json'), `${JSON.stringify(timeoutEvidence, null, 2)}\n`);
  }
  if (managedRuntimeServices.length > 0) {
    await writeFile(managedRuntimeServicesPath, `${JSON.stringify(managedRuntimeServices, null, 2)}\n`);
  }

  // A failed bootstrap stage means PHPUnit never got to run. Trust that over an
  // optimistic structured sidecar: reporting a pass because the sidecar claims
  // one is exactly how a red run shows up green.
  const stageLog = await readPhpunitStageLog(artifactDirectory, execution.timedOut);
  const stageFailure = (stageLog || '')
    .split('\n')
    .map((line) => line.trim())
    .find((line) => /^(STAGE_FAIL|STAGE_FATAL|STAGE_DIE):/.test(line)) || '';

  let results;
  try { results = json(await readFile(testResultsPath, 'utf8'), null); } catch { results = null; }
  const validResults = validTestResults(results);
  const structuredExecution = validResults && results.summary.total > 0 && !stageFailure;
  const preservedAggregate = phpunitAggregate(preservedOutput);
  const preservedOutputReferenced = validResults && Array.isArray(results.rawLogReferences) && results.rawLogReferences.some((reference) => reference?.path === 'files/phpunit-output.log' && reference?.kind === 'phpunit-output');
  const preservedOutputMatches = structuredExecution && preservedOutputReferenced && phpunitSummaryMatches(preservedAggregate, results.summary);
  const referencedOutput = structuredExecution ? await readMatchingPhpunitOutput(artifactDirectory, results) : '';
  const output = execution.timedOut
    ? `${JSON.stringify(timeoutEvidence)}\n`
    : redactSecrets( structuredExecution
    ? ((preservedOutputMatches && preservedOutput) || referencedOutput || stageLog || structuredPhpunitOutputUnavailable(results, recipeRun))
    : extractPhpunitOutput(stdout, stderr, recipeRun) );
  await writeFile(phpunitOutputPath, output);
  const aggregate = phpunitAggregate(output);
  if (!validResults) {
    results = { schema: 'wp-codebox/test-results/v1', status: 'unknown', summary: aggregate || emptyTestSummary(), suites: [], rawLogReferences: [] };
  }
  if (results && typeof results === 'object') {
    if (stageFailure) {
      results.summary = emptyTestSummary();
    } else if (!structuredExecution && aggregate) {
      results.summary = { ...results.summary, ...aggregate };
    }
    results.status = stageFailure ? 'failed' : normalizedTestStatus(results, aggregate, execution.status, validResults, suite);
    const references = Array.isArray(results.rawLogReferences) ? results.rawLogReferences : [];
    results.rawLogReferences = [
      // Once preserved, this is the canonical PHPUnit stream, not a stage or command log.
      { path: 'files/phpunit-output.log', kind: 'phpunit-output' },
      ...references.filter((reference) => reference?.path !== 'files/phpunit-output.log'),
      { path: 'logs/recipe-run.stdout.log', kind: 'recipe-run-stdout' },
      { path: 'logs/recipe-run.stderr.log', kind: 'recipe-run-stderr' },
    ];
    const evidenceReferences = [
      { kind: 'structured-test-results', uri: 'artifact://files/test-results.json' },
      { kind: 'raw-phpunit-output', uri: 'artifact://files/phpunit-output.log' },
      { kind: 'test-execution-diagnosis', uri: 'artifact://files/phpunit-execution-diagnosis.json' },
      { kind: 'recipe-run-steps', uri: 'artifact://files/recipe-run-steps.json' },
    ];
    if (timeoutEvidence) {
      evidenceReferences.push({ kind: 'wp-codebox-timeout-diagnostics', uri: 'artifact://files/wp-codebox-timeout-diagnostics.json' });
      evidenceReferences.push({ kind: 'recipe-run-payload', uri: 'artifact://files/recipe-run.json' });
    }
    if (managedRuntimeServices.length > 0) {
      evidenceReferences.push({ kind: 'managed-runtime-services', uri: 'artifact://files/managed-runtime-services.json' });
    }
    results.evidenceReferences = evidenceReferences;
    await writeFile(testResultsPath, `${JSON.stringify(results, null, 2)}\n`);
  }

  const diagnosis = await phpunitExecutionDiagnosis(artifactDirectory, results, execution, stageLog, recipeRunSteps, managedRuntimeServices, plan);
  if (expectedFiles !== undefined && (!execution.status || diagnosis.matched_test_files !== undefined) && !execution.timedOut && !execution.termination.signal
    && (diagnosis.matched_test_files !== expectedFiles || diagnosis.requested_test_files !== expectedFiles)) {
    const detail = `WP Codebox matched ${diagnosis.matched_test_files ?? 'an unknown number of'} of ${expectedFiles} planned files.`;
    Object.assign(diagnosis, { cause: 'phpunit_part_membership_mismatch', detail, remediation: 'Check that the discovery and execution recipes see the same suite files.' });
    results.status = 'failed';
    await writeFile(testResultsPath, `${JSON.stringify(results, null, 2)}\n`);
    process.stderr.write(`${detail}\n`);
  }
  await writeFile(path.join(filesDirectory, 'phpunit-execution-diagnosis.json'), `${JSON.stringify(diagnosis, null, 2)}\n`);

  // A changed-file scope only reaches a suite when this adapter has already
  // established that the suite declares those files (suiteChangedScopeBySuite).
  // So "requested N, executed 0" is never a legitimate empty suite: the scope
  // failed to select files the suite owns. The generic zero-test policy
  // (`phpunit_no_tests`, default "skipped") must not apply here, or a PR that
  // edits a suite-owned test silently disables that suite for itself and the
  // gate reports a pass having run nothing (Extra-Chill/homeboy-extensions#2882,
  // Automattic/wp-codebox#2528). Fail closed, whatever that setting says.
  if (results && typeof results === 'object' && diagnosis.executed_tests === 0 && SCOPED_ZERO_TEST_CAUSES.has(diagnosis.cause)) {
    results.status = 'failed';
    await writeFile(testResultsPath, `${JSON.stringify(results, null, 2)}\n`);
    process.stdout.write(`SCOPED_ZERO_TESTS_FAILED cause=${diagnosis.cause}: the changed-file scope selected suite-owned tests but none executed; refusing to report this suite as passed.\n`);
  }

  // A recipe WP Codebox refused or aborted never ran anything; it is a failure
  // whatever exit code or phpunit_no_tests policy applies (#19563).
  if (results && typeof results === 'object' && diagnosis.recipe_error) {
    results.status = 'failed';
    await writeFile(testResultsPath, `${JSON.stringify(results, null, 2)}\n`);
  }

  process.stdout.write('Structured PHPUnit evidence: artifact://files/test-results.json\n');
  process.stdout.write('Full PHPUnit output: artifact://files/phpunit-output.log\n');
  process.stdout.write('PHPUnit execution diagnosis: artifact://files/phpunit-execution-diagnosis.json\n');
  process.stdout.write('Recipe run step ledger: artifact://files/recipe-run-steps.json\n');
  if (timeoutEvidence) {
    process.stdout.write(`${JSON.stringify(timeoutEvidence)}\n`);
  }
  if (stageFailure) {
    process.stdout.write(`BOOTSTRAP FAILURE: ${stageFailure.replace(/^STAGE_(FAIL|FATAL|DIE):/, '')}\n`);
  }
  if (diagnosis.executed_tests === 0) {
    process.stdout.write(`PHPUNIT_ZERO_TESTS cause=${diagnosis.cause}\n`);
    process.stdout.write(`  ${diagnosis.detail}\n`);
    process.stdout.write(`  ${diagnosis.remediation}\n`);
    if (diagnosis.recipe_error) {
      process.stdout.write(`  recipe error: ${diagnosis.recipe_error.name}: ${diagnosis.recipe_error.message}\n`);
      for (const issue of diagnosis.recipe_error.issues) {
        process.stdout.write(`  recipe issue: code=${issue.code || 'unknown'} path=${issue.path || '$'} message=${issue.message || ''}\n`);
      }
    }
    const declared = declaredZeroTestFailure(suite, results?.summary?.total);
    if (declared) {
      process.stdout.write(`PHPUNIT_ZERO_TESTS_FAILED: suite "${suite.name || 'default'}" declares ${declared.files.length} test file(s) under ${declared.directories.join(', ')} but PHPUnit executed 0 tests; refusing to report this suite as passed. Set phpunit_no_tests to "skipped" only if an empty run is expected.\n`);
    }
  }
  if (managedRuntimeServices.length > 0) {
    process.stdout.write('Managed runtime service evidence: artifact://files/managed-runtime-services.json\n');
  }
  return { status: results.status, diagnosis };
}
// A selected test set must either execute or say why it did not. The sandbox
// bootstrap logs stage markers to a diagnostic file; classify them so a zero
// count names the failing seam instead of reporting an empty pass. The
// recipe-run step ledger supplies the stage identity for runs that never
// reached the sandbox bootstrap at all (or that stopped inside a recipe step),
// and is evaluated before the bootstrap_evidence_unavailable fallback so the
// most specific stage wins.
// The first managed runtime service that never reached a usable state. Reads
// upstream WP Codebox lifecycle evidence only; it never infers a failure from
// log text.
function unprovisionedRuntimeService(managedRuntimeServices) {
  return (Array.isArray(managedRuntimeServices) ? managedRuntimeServices : [])
    .filter(isObject)
    .find((service) => {
      const code = isObject(service.diagnostic) ? service.diagnostic.code : undefined;
      if (typeof code === 'string') {
        return RUNTIME_SERVICE_PREEXECUTION_FAILURES.has(code);
      }
      // No diagnostic code: trust the lifecycle, but only when it never reached
      // readiness. A released service completed its job.
      return service.lifecycle === 'failed' && service.readiness !== 'ready';
    });
}

async function phpunitExecutionDiagnosis(artifactDirectory, results, execution, stageLog, recipeRunSteps, managedRuntimeServices, plan) {
  const summary = isObject(results?.summary) ? results.summary : {};
  const executed = Number.isInteger(summary.total) ? summary.total : 0;
  const markers = stageLog === null
    ? []
    : stageLog.split('\n').filter((line) => /^(STAGE_FAIL|STAGE_FATAL|STAGE_DIE|NO_TEST_FILES|DISCOVERY:|SCOPED_TEST_FILES|PLUGIN_DETECTED|THEME_DETECTED|THEME_LOAD|PLUGIN_ACTIVATE|NOTICE:no plugin entry file)/.test(line.trim()));
  const has = (pattern) => markers.some((line) => pattern.test(line));
  const scoped = markers.map((line) => line.match(/^SCOPED_TEST_FILES requested=(\d+) matched=(\d+)/)).find(Boolean);
  const discovery = markers.map((line) => line.match(/^DISCOVERY:.*\bfound=(\d+)/)).find(Boolean);

  const targetActivated = componentIsTheme
    ? has(new RegExp(`^THEME_LOAD ${escapeRegExp(slug)}(\\s|$)`))
    : has(new RegExp(`^PLUGIN_ACTIVATE(_OK)? ${escapeRegExp(slug)}/`));
  // A project bootstrap activates the theme itself, so the runner logs nothing
  // about it there and a missing marker is not evidence of a missing mount.
  const targetNotLoaded = componentIsTheme
    ? plan.target.activate && !targetActivated
    : has(/^NOTICE:no plugin entry file/) || !has(/^(PLUGIN_DETECTED|THEME_DETECTED)/);
  const activation = {
    target_load_mode: plan.targetLoadMode,
    target: { slug, source: root, source_subpath: subpath || null, activate: plan.target.activate, activated: targetActivated },
    validation_dependencies: dependencies.map(({ slug: dependencySlug, source }) => ({
      slug: dependencySlug,
      source,
      activate: true,
      activated: has(new RegExp(`^PLUGIN_ACTIVATE(_OK)? ${escapeRegExp(dependencySlug)}/`)),
    })),
    order: plan.order,
  };

  const classification = (() => {
    if (has(/^STAGE_FAIL:activation/)) {
      return {
        cause: 'activation_failed',
        detail: 'Plugin activation raised a throwable before PHPUnit discovery.',
        remediation: 'Read the STAGE_FAIL:activation trace in the stage log; a validation dependency may be missing from validation_dependencies.',
      };
    }
    if (has(/^(STAGE_FAIL|STAGE_FATAL|STAGE_DIE)/)) {
      const marker = markers.find((line) => /^(STAGE_FAIL|STAGE_FATAL|STAGE_DIE)/.test(line)) || '';
      const stage = marker.split(':')[1] || 'unknown';
      return {
        cause: 'bootstrap_failed',
        detail: `The sandbox bootstrap failed at stage '${stage}': ${marker}`,
        remediation: 'Read the failing stage trace in the stage log excerpt below and in artifact://files/phpunit-output.log.',
      };
    }
    if (executed > 0) {
      return { cause: 'tests_executed', detail: `PHPUnit executed ${executed} test(s).`, remediation: 'No execution diagnosis is required.' };
    }
    // Ranked above the runtime crash and every ledger-derived cause by the same
    // rule the crash branch states: a dependency that never came up is what
    // stopped the run, and everything downstream of it -- an unparseable
    // payload, an empty step ledger, a truncated log -- is wreckage. Ranked
    // above the crash specifically because provisioning precedes execution, so
    // a service that failed to provision cannot itself be a consequence of a
    // trap that happened later.
    const failedService = unprovisionedRuntimeService(managedRuntimeServices);
    if (failedService) {
      const diagnostic = isObject(failedService.diagnostic) ? failedService.diagnostic : {};
      const provider = typeof failedService.provider === 'string' ? failedService.provider : 'unknown';
      const command = typeof diagnostic.command === 'string' ? diagnostic.command : null;
      const service = `The '${failedService.id}' ${failedService.kind} service`;
      const evidence = 'Inspect artifact://files/managed-runtime-services.json for the service lifecycle evidence.';
      if (diagnostic.code === 'provider-unavailable') {
        return {
          cause: 'runtime_service_provider_unavailable',
          detail: `${service} could not be provisioned because its '${provider}' provider is unavailable on this host${command ? ` (${command} was not found)` : ''}, so PHPUnit never started.`,
          remediation: `Run the test on a host that provides '${provider}', or select a provider this host can satisfy with the wp_codebox_database_service setting. ${evidence}`,
        };
      }
      return {
        cause: 'runtime_service_provision_failed',
        detail: `${service} never became usable (${diagnostic.code || failedService.lifecycle}), so PHPUnit never started.`,
        remediation: `${evidence} logs/recipe-run.stderr.log retains the provisioning output.`,
      };
    }
    // Ranked under the stage markers, which name the failing seam directly, and
    // over every ledger-derived cause: with a trapped runtime the ledger is a
    // description of the wreckage, not of what stopped the run.
    if (execution?.runtimeCrash) {
      const crash = execution.runtimeCrash;
      return {
        cause: 'runtime_crashed',
        detail: `The WP Codebox runtime raised an unclaimed fatal error before PHPUnit executed (${crash.id}): ${crash.message}`,
        remediation: crash.wasm_frame
          ? 'A PHP-WASM trap leaves the interpreter unusable, so the recipe-run cannot recover. Read logs/recipe-run.stderr.log for the faulting stack and identify the PHP call that trapped; an unsupported extension call (for example async mysqli polling) is the usual cause.'
          : 'Read logs/recipe-run.stderr.log for the faulting stack; the runtime terminated before PHPUnit could be invoked.',
      };
    }
    // WP Codebox reports a recipe it refused (validation) or aborted as a
    // top-level `error` object with no executions. That error is the cause;
    // the empty step ledger is only its consequence.
    if (recipeRunSteps?.recipe_error) {
      const recipeError = recipeRunSteps.recipe_error;
      // WP Codebox reports Composer preparation failures before sandbox steps run.
      if (recipeError.message.startsWith('Recipe extra plugin source requires Composer autoload but could not be prepared:')) {
        return {
          cause: 'dependency_hydration_failed',
          category: 'infrastructure',
          detail: `Error: WordPress plugin dependency hydration failed: ${recipeError.message}`,
          remediation: 'Check Composer and the named plugin source in the gate environment.',
          recipe_error: recipeError,
        };
      }
      if (isRuntimeDownloadFailure(recipeError)) {
        return {
          cause: 'runtime_download_failed',
          category: 'infrastructure',
          detail: `WP Codebox could not download a file its runtime needs, so PHPUnit never started (${recipeError.name}): ${recipeError.message}`,
          remediation: 'Restore network access from the gate environment to the URL named in the error, then re-gate the same candidate; no code change is needed. artifact://files/recipe-run-steps.json retains the structured error.',
          recipe_error: recipeError,
        };
      }
      const validation = recipeError.name === 'RecipeValidationError';
      const issues = recipeError.issues.map((issue) => `[${issue.code || 'issue'}] ${issue.path || '$'}: ${issue.message || ''}`.trim());
      return {
        cause: validation ? 'recipe_validation_failed' : 'recipe_run_failed',
        ...(validation ? { category: 'infrastructure' } : {}),
        detail: `WP Codebox ${validation ? 'rejected the recipe during validation' : 'failed the recipe-run'} (${recipeError.name || 'Error'}): ${recipeError.message || 'no message'}${issues.length > 0 ? ` Issues: ${issues.join('; ')}` : ''}`,
        remediation: validation
          ? 'Fix the recipe inputs named by each issue path; a validation dependency that is not a plugin (for example a theme) cannot be mounted as an extra plugin. artifact://files/recipe-run-steps.json retains the structured error.'
          : 'Read the recipe-run error in artifact://files/recipe-run-steps.json and logs/recipe-run.stdout.log.',
        recipe_error: recipeError,
      };
    }
    if (recipeRunSteps?.parse_status === 'unparseable') {
      return {
        cause: 'recipe_run_payload_unparseable',
        detail: 'The recipe-run JSON payload could not be parsed, so no execution step ledger is available.',
        remediation: 'Read logs/recipe-run.stdout.log and logs/recipe-run.stderr.log for the raw recipe-run output; a crashed or truncated recipe-run may not have flushed its JSON summary.',
      };
    }
    if (recipeRunSteps?.parse_status === 'no_executions') {
      return {
        cause: 'recipe_run_no_executions',
        category: 'infrastructure',
        detail: 'The recipe-run payload parsed but declared no execution steps, so no sandbox step ran and PHPUnit never started.',
        // artifact://files/recipe-run-steps.json is an empty ledger by
        // definition here -- there is no step to inspect in it -- so it names
        // the symptom, not the cause. What explains why WP Codebox dispatched
        // no step at all lives in the raw recipe-run output, not its parsed
        // step list.
        remediation: 'Read logs/recipe-run.stdout.log and logs/recipe-run.stderr.log for why WP Codebox dispatched no step; artifact://files/recipe-run-steps.json will be an empty ledger by definition.',
      };
    }
    const failedRecipeStep = (recipeRunSteps?.executions || []).find((step) => Number.isInteger(step.exit_code) && step.exit_code !== 0);
    if (failedRecipeStep) {
      return {
        cause: 'recipe_step_failed',
        detail: `recipe step '${recipeStepName(failedRecipeStep)}' exited with code ${failedRecipeStep.exit_code} before PHPUnit executed.`,
        remediation: 'Read the failing step trace in artifact://files/phpunit-output.log and its ledger entry in artifact://files/recipe-run-steps.json; fix the command, dependency, or configuration that step depends on.',
      };
    }
    // A missing PHPUnit step is inferred from the ledger, so it must lose to
    // any stage marker that names the seam directly. The bootstrap legitimately
    // skips the PHPUnit invocation when discovery or the changed-file scope
    // matched nothing, and `NO_TEST_FILES` / `SCOPED_TEST_FILES ... matched=0`
    // is a sharper answer than "no step invoked PHPUnit". With no stage log
    // there is no sharper answer, so the ledger wins there.
    const phpunitStepNotExecuted = {
      cause: 'phpunit_step_not_executed',
      detail: `The recipe-run ledger recorded ${recipeRunSteps?.executions?.length ?? 0} execution step(s) but none invoked PHPUnit, so test execution never started.`,
      remediation: 'Inspect artifact://files/recipe-run-steps.json for the step ledger and artifact://files/phpunit-output.log for the setup output that was retained.',
    };
    if (stageLog === null) {
      if (recipeRunSteps?.phpunit_executed === false) {
        return phpunitStepNotExecuted;
      }
      return {
        cause: 'bootstrap_evidence_unavailable',
        detail: 'The sandbox produced no PHPUnit stage log, so the run did not reach the bootstrap that records stage markers.',
        remediation: 'Inspect artifact://files/phpunit-output.log and logs/recipe-run.stderr.log for a runtime or recipe-level failure.',
      };
    }
    if (targetNotLoaded) {
      return componentIsTheme ? {
        cause: 'target_component_not_mounted',
        detail: `The sandbox never loaded the theme under review (${slug}); its mount or style.css header is missing.`,
        remediation: 'Confirm wp_codebox_source_root/wp_codebox_source_subpath resolve to the theme directory, and that a child theme mounts its parent through wp_codebox_phpunit_mounts.',
      } : {
        cause: 'target_component_not_mounted',
        detail: `The sandbox never loaded an entry file for the component under review (${slug}); its mount or plugin header is missing.`,
        remediation: 'Confirm wp_codebox_source_root/wp_codebox_source_subpath resolve to a directory containing the plugin entry file.',
      };
    }
    if (scoped && Number(scoped[1]) > 0 && Number(scoped[2]) === 0) {
      const untranslated = changedTestFileScope.untranslated;
      if (untranslated.length > 0) {
        return {
          cause: 'changed_file_sandbox_path_untranslated',
          detail: `${untranslated.length} selected path(s) could not be mapped into the sandbox, so the filter could not match them: ${untranslated.slice(0, 10).join(', ')}`,
          remediation: 'Confirm the selected paths sit under the mounted component (wp_codebox_source_root/wp_codebox_source_subpath) or under a configured wp_codebox_phpunit_mounts entry.',
        };
      }
      return {
        cause: 'changed_file_filter_mismatch',
        detail: `The changed-file scope requested ${scoped[1]} file(s) and matched 0 discovered test files.`,
        remediation: 'Confirm the selected paths sit under the configured PHPUnit test root and match the suite\'s discovery suffixes/prefixes.',
      };
    }
    if (has(/^NO_TEST_FILES/) || (discovery && Number(discovery[1]) === 0)) {
      return {
        cause: 'phpunit_discovery_empty',
        detail: 'PHPUnit discovery found no test files under the configured test root.',
        remediation: 'Check wp_codebox_phpunit_test_root and the phpunit.xml testsuite directories against the mounted component.',
      };
    }
    if (recipeRunSteps?.phpunit_executed === false) {
      return phpunitStepNotExecuted;
    }
    return {
      cause: 'suite_reported_no_tests',
      detail: 'The sandbox completed bootstrap and discovery but the assembled suite contained no test cases.',
      remediation: 'Confirm the discovered files declare concrete PHPUnit\\Framework\\TestCase subclasses with runnable test methods.',
    };
  })();

  return {
    schema: 'homeboy/wordpress-phpunit-execution-diagnosis/v1',
    executed_tests: executed,
    recipe_run_exit_code: execution.status,
    ...(scoped ? { requested_test_files: Number(scoped[1]), matched_test_files: Number(scoped[2]) } : {}),
    scope: {
      selected_test_file: selectedTestFile || null,
      changed_test_files: changedTestFiles,
      changed_test_files_sandbox: changedTestFileScope.sandbox,
      changed_test_files_untranslated: changedTestFileScope.untranslated,
      test_root: phpunitProfile.testRoot,
      phpunit_config: phpunitProfile.config || null,
    },
    activation,
    ...classification,
    evidence: [
      { kind: 'raw-phpunit-output', uri: 'artifact://files/phpunit-output.log' },
      { kind: 'structured-test-results', uri: 'artifact://files/test-results.json' },
      { kind: 'recipe-options', uri: 'artifact://wp-codebox-phpunit-recipe-options.json' },
      { kind: 'recipe-provenance', uri: 'artifact://wp-codebox-phpunit-provenance.json' },
      { kind: 'recipe-run-steps', uri: 'artifact://files/recipe-run-steps.json' },
    ],
    stage_markers: markers.slice(0, 60),
  };
}
async function readPhpunitStageLog(artifactDirectory, bounded = false) {
  const stageRoot = path.join(artifactDirectory, 'files', 'phpunit');
  const candidates = [path.join(stageRoot, '.pg-test-result.txt')];
  try {
    for (const entry of await readdir(stageRoot, { withFileTypes: true })) {
      if (entry.isDirectory()) {
        candidates.push(path.join(stageRoot, entry.name, '.pg-test-result.txt'));
      }
    }
  } catch {}
  for (const candidate of candidates) {
    try { return bounded ? (await readBoundedText(candidate)).text : await readFile(candidate, 'utf8'); } catch {}
  }
  return null;
}
async function readMatchingPhpunitOutput(artifactDirectory, results) {
  const references = [
    ...(Array.isArray(results.rawLogReferences) ? results.rawLogReferences : []),
    ...(Array.isArray(results.suites) ? results.suites.flatMap((suite) => Array.isArray(suite?.rawLogReferences) ? suite.rawLogReferences : []) : []),
  ];
  const canonicalRoot = await realpath(artifactDirectory);
  const seen = new Set();
  for (const reference of references) {
    if (!['phpunit-output', 'commands-log'].includes(reference?.kind) || typeof reference.path !== 'string' || seen.has(reference.path)) {
      continue;
    }
    seen.add(reference.path);
    if (path.isAbsolute(reference.path) || reference.path.includes('\\') || reference.path.split('/').includes('..')) {
      continue;
    }
    const candidate = path.resolve(canonicalRoot, reference.path);
    if (!candidate.startsWith(`${canonicalRoot}${path.sep}`)) {
      continue;
    }
    try {
      const stat = await lstat(candidate);
      const canonical = await realpath(candidate);
      if (!stat.isFile() || stat.isSymbolicLink() || stat.size > 8 * 1024 * 1024 || !canonical.startsWith(`${canonicalRoot}${path.sep}`)) {
        continue;
      }
      const output = await readFile(canonical, 'utf8');
      const aggregate = reference.kind === 'commands-log' ? phpunitCommandLogAggregate(output) : phpunitAggregate(output);
      if (phpunitSummaryMatches(aggregate, results.summary)) {
        return output;
      }
    } catch {}
  }
  return '';
}
function phpunitCommandLogAggregate(output) {
  const sections = [...output.matchAll(/(?:^|\n---\n)(\[[^\]\n]+\]\s+wordpress\.phpunit\b[\s\S]*?)(?=\n---\n\[[^\]\n]+\]\s+\S|$)/g)]
    .map((match) => phpunitAggregate(match[1]))
    .filter(Boolean);
  if (sections.length === 0) {
    return phpunitAggregate(output);
  }
  return sections.reduce((aggregate, section) => ({
    total: aggregate.total + section.total,
    passed: aggregate.passed + section.passed,
    failed: aggregate.failed + section.failed,
    skipped: aggregate.skipped + section.skipped,
    assertions: aggregate.assertions + section.assertions,
  }), { total: 0, passed: 0, failed: 0, skipped: 0, assertions: 0 });
}
function phpunitSummaryMatches(aggregate, summary) {
  return aggregate !== null && ['total', 'passed', 'failed', 'skipped'].every((key) => aggregate[key] === summary[key]);
}
function escapeRegExp(value) {
  return String(value).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}
function validTestResults(results) {
  if (!isObject(results) || results.schema !== 'wp-codebox/test-results/v1' || !['passed', 'failed', 'skipped', 'unknown'].includes(results.status) || !isObject(results.summary)) {
    return false;
  }
  return ['total', 'passed', 'failed', 'skipped'].every((key) => Number.isInteger(results.summary[key]) && results.summary[key] >= 0);
}
function emptyTestSummary() {
  return { total: 0, passed: 0, failed: 0, skipped: 0, unknown: 0 };
}
// The declared test directories of `suite` when a zero-test result must fail
// despite the default `phpunit_no_tests` skip, else null. An explicit
// `phpunit_no_tests` setting always wins.
function declaredZeroTestFailure(suite, total) {
  if (total !== 0 || (typeof settings.phpunit_no_tests === 'string' && settings.phpunit_no_tests !== '')) {
    return null;
  }
  const declared = declaredDirectoryTestFilesBySuite.get(suite);
  return declared && declared.files.length > 0 ? declared : null;
}
function normalizedTestStatus(results, aggregate, executionStatus, validResults, suite) {
  if (executionStatus !== 0 || (validResults && results.status === 'failed') || aggregate?.failed > 0) {
    return 'failed';
  }
  if (!validResults) {
    return 'unknown';
  }
  const total = aggregate?.total ?? results.summary.total;
  if (total === 0) {
    if (declaredZeroTestFailure(suite, total)) {
      return 'failed';
    }
    return ['skip', 'skipped'].includes(settings.phpunit_no_tests || 'skipped') ? 'skipped' : 'failed';
  }
  if (results.status === 'unknown' && aggregate) {
    return 'passed';
  }
  return results.status;
}
function parseRecipeRunPayload(stdout, stderr = '') {
  const payload = json(stdout.trim(), null) || extractRecipeRunJson(stdout);
  if (payload === null) {
    return {
      payload: null,
      executions: [],
      phpunitIndexes: [],
      parse_status: 'unparseable',
      parse_diagnostics: recipeRunParseDiagnostics(stdout, stderr),
    };
  }
  const executions = isObject(payload) && Array.isArray(payload.executions) ? payload.executions : [];
  const recipeError = recipeRunError(payload);
  const phpunitIndexes = [];
  executions.forEach((execution, index) => { if (isPhpunitExecution(execution)) { phpunitIndexes.push(index); } });
  return {
    payload,
    executions,
    phpunitIndexes,
    parse_status: executions.length > 0 ? 'executions' : 'no_executions',
    ...(recipeError ? { recipe_error: recipeError } : {}),
  };
}
function recipeRunError(payload) {
  const error = isObject(payload) ? payload.error : undefined;
  if (!isObject(error) && !(typeof error === 'string' && error !== '')) {
    return null;
  }
  if (typeof error === 'string') {
    return { name: 'Error', message: redactSecrets(error), issues: [] };
  }
  const cause = recipeRunError({ error: error.cause });
  const text = (value) => (typeof value === 'string' ? redactSecrets(value) : undefined);
  return {
    name: text(error.name) || 'Error',
    message: text(error.message) || '',
    issues: (Array.isArray(error.issues) ? error.issues : []).filter(isObject).map((issue) => clean({
      code: text(issue.code),
      path: text(issue.path),
      message: text(issue.message),
    })),
    ...(text(error.code) ? { code: text(error.code) } : {}),
    ...(cause ? { cause } : {}),
  };
}
// The download errors WP Codebox raises for itself, matched from the start of
// the message (after its own phase and blueprint-step prefixes) so that text a
// candidate prints, which may quote any URL, never matches. The wp-cli.phar URL
// belongs to the runtime, so every failure to fetch it counts. A recipe can
// choose a source URL or WordPress version, so those count only when the
// reason is a network error, HTTP 429 or HTTP 5xx, not a 404.
function isRuntimeDownloadFailure(recipeError) {
  const shapes = [
    /^Could not download "https?:\/\/[^"\s]+\/wp-cli\.phar"/,
    /^Failed to download wp-cli\.phar https?:\/\/\S+: /,
    /^Failed to download recipe source https?:\/\/\S+: (?:network error: |HTTP (?:429|5\d\d) )/,
    /^Unable to resolve Playground startup asset \S+ for WordPress \S+ from https?:\/\/\S+: (?:fetch failed$|HTTP (?:429|5\d\d)\b)/,
  ];
  for (let error = recipeError; error; error = error.cause) {
    const message = error.message.replace(/^Recipe phase \w+ failed: /, '').replace(/^Error when executing the blueprint step #\d+: /, '');
    if (shapes.some((shape) => shape.test(message))) {
      return true;
    }
  }
  return false;
}
function extractRecipeRunJson(stdout) {
  const candidates = [];
  for (let start = 0; start < stdout.length; start += 1) {
    if (stdout[start] !== '{') {
      continue;
    }
    let depth = 0;
    let quoted = false;
    let escaped = false;
    for (let end = start; end < stdout.length; end += 1) {
      const character = stdout[end];
      if (quoted) {
        if (escaped) {
          escaped = false;
        } else if (character === '\\') {
          escaped = true;
        } else if (character === '"') {
          quoted = false;
        }
        continue;
      }
      if (character === '"') {
        quoted = true;
      } else if (character === '{') {
        depth += 1;
      } else if (character === '}') {
        depth -= 1;
        if (depth === 0) {
          const candidate = json(stdout.slice(start, end + 1), null);
          if (isObject(candidate)) {
            candidates.push(candidate);
          }
          break;
        }
      }
    }
  }
  return candidates.findLast((candidate) => Array.isArray(candidate.executions)) || candidates.at(-1) || null;
}
function recipeRunParseDiagnostics(stdout, stderr) {
  const diagnostic = (value) => {
    const redacted = redactSecrets(typeof value === 'string' ? value : '');
    const bytes = Buffer.byteLength(redacted);
    const excerpt = Buffer.from(redacted).subarray(0, 4096).toString('utf8');
    return { bytes, truncated: bytes > 4096, excerpt };
  };
  return {
    reason: 'recipe-run stdout did not contain a complete JSON object payload',
    stdout: diagnostic(stdout),
    stderr: diagnostic(stderr),
  };
}
// A PHPUnit invocation is identified by its recipe command name when the
// payload carries one, and otherwise by the PHPUnit output signatures it
// produced. Composer install and plugin activation payloads are setup JSON and
// never match these signatures, so a ledger that records only those steps is
// correctly reported as not having executed PHPUnit.
function isPhpunitExecution(execution) {
  if (!execution || typeof execution !== 'object') {
    return false;
  }
  if (typeof execution.command === 'string' && /phpunit/i.test(execution.command)) {
    return true;
  }
  const output = `${typeof execution.stdout === 'string' ? execution.stdout : ''}\n${typeof execution.stderr === 'string' ? execution.stderr : ''}`;
  return /PHPUnit\s+\d+\.\d+|\bOK\s*\(\s*\d+\s+tests?|\bTests:\s*\d+,\s*Assertions:/i.test(output);
}
function integerExitCode(execution) {
  const value = execution?.exitCode ?? execution?.exit_code;
  return Number.isInteger(value) ? value : undefined;
}
function buildRecipeRunStepsLedger(recipeRun) {
  const executions = recipeRun.executions.map((execution, index) => {
    const stdout = typeof execution?.stdout === 'string' ? execution.stdout : '';
    const stderr = typeof execution?.stderr === 'string' ? execution.stderr : '';
    return clean({
      index,
      command: typeof execution?.command === 'string' && execution.command !== '' ? execution.command : undefined,
      status: typeof execution?.status === 'string' && execution.status !== '' ? execution.status : undefined,
      exit_code: integerExitCode(execution),
      stdout_bytes: Buffer.byteLength(stdout),
      stderr_bytes: Buffer.byteLength(stderr),
      phpunit: recipeRun.phpunitIndexes.includes(index),
    });
  });
  return {
    schema: 'homeboy/wordpress-recipe-run-steps/v1',
    parse_status: recipeRun.parse_status,
    phpunit_executed: recipeRun.phpunitIndexes.length > 0,
    phpunit_step_indexes: recipeRun.phpunitIndexes,
    executions,
    ...(recipeRun.parse_diagnostics ? { parse_diagnostics: recipeRun.parse_diagnostics } : {}),
    ...(recipeRun.recipe_error ? { recipe_error: recipeRun.recipe_error } : {}),
  };
}
function recipeStepName(step) {
  return step?.command || `step ${step?.index ?? '?'}`;
}
function noPhpunitExecutionBanner(recipeRun) {
  const steps = recipeRun.executions.map((execution, index) => {
    const command = recipeStepName({ ...execution, index });
    const exitCode = integerExitCode(execution);
    const stdoutBytes = typeof execution?.stdout === 'string' ? Buffer.byteLength(execution.stdout) : 0;
    const stderrBytes = typeof execution?.stderr === 'string' ? Buffer.byteLength(execution.stderr) : 0;
    return `  [${index}] ${command} (exit_code=${exitCode === undefined ? 'unset' : exitCode}, stdout=${stdoutBytes}B, stderr=${stderrBytes}B)`;
  });
  return [
    '============================================================',
    'WP_CODEBOX_RECIPE_RUN: NO_PHPUNIT_EXECUTION',
    `The recipe-run payload reported ${recipeRun.executions.length} execution step(s), but none invoked PHPUnit.`,
    'Test execution never started; the setup output below is retained for the record.',
    'Structured step ledger: artifact://files/recipe-run-steps.json',
    ...steps,
    '============================================================',
    '',
  ].join('\n');
}
function structuredPhpunitOutputUnavailable(results, recipeRun) {
  const summary = results.summary;
  const setupOutput = recipeRun.executions.flatMap((execution) => [execution?.stdout, execution?.stderr]).filter((value) => typeof value === 'string' && value !== '').join('');
  if (setupOutput) {
    return setupOutput;
  }
  return [
    '============================================================',
    'WP_CODEBOX_PHPUNIT_OUTPUT: UNAVAILABLE',
    `Structured results report ${summary.total} test(s), ${summary.failed} failed, but no raw PHPUnit output artifact was retained.`,
    '============================================================',
    '',
  ].join('\n');
}
function extractPhpunitOutput(stdout, stderr, recipeRun) {
  const parsed = recipeRun || parseRecipeRunPayload(stdout);
  if (parsed.payload === null) {
    return stdout + stderr;
  }
  const chunks = [];
  for (const execution of parsed.executions) {
    if (typeof execution?.stdout === 'string') { chunks.push(execution.stdout); }
    if (typeof execution?.stderr === 'string') { chunks.push(execution.stderr); }
  }
  // A setup-only run must not read like a successful-but-empty PHPUnit run.
  // Make the missing PHPUnit step explicit with a machine-greppable banner.
  if (parsed.executions.length > 0 && parsed.phpunitIndexes.length === 0) {
    return `${noPhpunitExecutionBanner(parsed)}${chunks.join('')}`;
  }
  if (chunks.length > 0) {
    return chunks.join('');
  }
  return stdout + stderr;
}
function phpunitAggregate(output) {
  const ok = output.match(/\bOK \((\d+) tests?,\s*(\d+) assertions?\)/i);
  if (ok) {
    return { total: Number(ok[1]), passed: Number(ok[1]), failed: 0, skipped: 0, assertions: Number(ok[2]) };
  }
  const summary = [...output.matchAll(/\bTests:\s*(\d+),\s*Assertions:\s*(\d+)([^\n]*)/gi)].pop();
  if (!summary) { return null; }
  const total = Number(summary[1]);
  const assertions = Number(summary[2]);
  const tail = summary[3];
  const count = (name) => Number((tail.match(new RegExp(`\\b${name}:\\s*(\\d+)`, 'i')) || [])[1] || 0);
  const failed = count('Errors') + count('Failures');
  const skipped = count('Skipped') + count('Incomplete');
  return { total, passed: Math.max(0, total - failed - skipped), failed, skipped, assertions };
}
// Resolve the ordered suite list a component declares.
//
// `wp_codebox_phpunit_config` names a single config, which cannot express a
// component whose tests are split across several. Such components previously
// dropped out of the managed runner and invoked PHPUnit directly, forfeiting
// structured counts and per-suite attribution. `wp_codebox_phpunit_suites`
// declares those configs so one managed run reports each of them.
//
// A single config stays exactly equivalent to a one-entry list, so existing
// components are unaffected and the two settings never both apply.
//
// A suite also declares where it runs. Every suite executed in a sandbox was
// the implicit rule, which silently mis-ran suites whose tests bootstrap
// without WordPress: the sandbox discovered none of their files and reported
// zero executed tests rather than a clear error. `runtime` makes the choice
// explicit and defaults to `sandbox`, so existing declarations are unchanged.
function resolvePhpunitSuites(configuration) {
  const declared = configuration.wp_codebox_phpunit_suites;
  const legacy = typeof configuration.wp_codebox_phpunit_config === 'string'
    ? configuration.wp_codebox_phpunit_config
    : '';
  if (declared !== undefined && !Array.isArray(declared)) {
    throw new Error('wp_codebox_phpunit_suites must be an array of { name, config } entries.');
  }
  if (!Array.isArray(declared) || declared.length === 0) {
    return [{ name: '', config: legacy, runtime: 'sandbox', preloadFiles: null }];
  }
  if (legacy) {
    throw new Error('Set either wp_codebox_phpunit_config or wp_codebox_phpunit_suites, not both.');
  }
  const seen = new Set();
  return declared.map((entry, index) => {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
      throw new Error(`wp_codebox_phpunit_suites[${index}] must be an object with name and config.`);
    }
    const name = typeof entry.name === 'string' ? entry.name.trim() : '';
    const config = typeof entry.config === 'string' ? entry.config.trim() : '';
    if (!name || !/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(name)) {
      throw new Error(`wp_codebox_phpunit_suites[${index}].name must match [A-Za-z0-9][A-Za-z0-9._-]*.`);
    }
    if (!config) {
      throw new Error(`wp_codebox_phpunit_suites[${index}].config is required.`);
    }
    if (seen.has(name)) {
      throw new Error(`wp_codebox_phpunit_suites contains a duplicate suite name: ${name}.`);
    }
    seen.add(name);
    const runtime = entry.runtime === undefined ? 'sandbox' : entry.runtime;
    if (!PHPUNIT_SUITE_RUNTIMES.includes(runtime)) {
      throw new Error(`wp_codebox_phpunit_suites[${index}].runtime must be one of ${PHPUNIT_SUITE_RUNTIMES.join(', ')}.`);
    }
    // Under managed bootstrap the config's own bootstrap attribute never runs,
    // so a suite whose base classes live there needs them preloaded. Declaring
    // that per suite is the difference between the shared list every suite
    // gets and the one this suite actually needs.
    const preloadFiles = entry.preload_files === undefined ? null : entry.preload_files;
    if (preloadFiles !== null && (!Array.isArray(preloadFiles) || preloadFiles.some((file) => typeof file !== 'string' || file === ''))) {
      throw new Error(`wp_codebox_phpunit_suites[${index}].preload_files must be an array of non-empty strings.`);
    }
    return { name, config, runtime, preloadFiles };
  });
}

// Synthesize a default suite for a managed-bootstrap component that declares
// no PHPUnit config at all.
//
// Before this, an empty `suite.config` reached WP Codebox with nothing to
// probe but the component's own config -- absent here by
// definition, since a discoverable one is handled below -- so discovery found
// no members, the recipe dispatched no steps, and the run reported a
// zero-test pass. A component that ships tests under the conventional tests/
// directory and declares managed bootstrap has everything needed to run
// without a config file duplicated into every such consumer; a component that
// ships neither a config nor discoverable tests has nothing to run and must
// fail here, before any sandbox work begins, naming exactly why.
//
// Returns the mount this run must add so the generated config is readable
// inside the sandbox at the path this function assigns to `suite.config`, or
// null when no synthesis applies (explicit config, compatible discovered
// config, or non-managed bootstrap).
async function synthesizeManagedDefaultSuite(suite, pluginDirectory, configuration, componentSlug, workDirectory) {
  if (suite.config || defaultPhpunitConfig || (configuration.wp_codebox_phpunit_bootstrap_mode || 'auto') !== 'managed') {
    return null;
  }
  // Reuses `suiteDeclaresFile` -- the same rule a real <directory suffix="Test.php">
  // config entry would produce -- instead of a second membership implementation.
  // Plugin-relative here because `findDeclaredTestFiles` walks the plugin
  // source tree directly.
  const pluginRelativeMembership = {
    known: true,
    files: [],
    directories: [{ path: MANAGED_DEFAULT_SUITE_TEST_DIRECTORY, suffix: 'Test.php', prefix: '' }],
    excludes: [],
  };
  const discovered = await findDeclaredTestFiles(pluginDirectory, pluginRelativeMembership);
  if (discovered.length === 0) {
    throw new Error(
      `wp_codebox_phpunit_bootstrap_mode is "managed" for "${componentSlug}" but no PHPUnit config compatible with the harness exists and no ${MANAGED_DEFAULT_SUITE_TEST_DIRECTORY}/**/*Test.php files were found under ${pluginDirectory}. `
      + `Declare wp_codebox_phpunit_config or wp_codebox_phpunit_suites, or add PHPUnit tests under ${MANAGED_DEFAULT_SUITE_TEST_DIRECTORY}/ so the managed runner has something to execute.`,
    );
  }
  const configFileName = 'wp-codebox-managed-phpunit-default.xml';
  const hostConfigPath = path.join(workDirectory, configFileName);
  // A theme is mounted read-write from its checkout, where mounting a file
  // inside it leaves an empty placeholder behind. Keep its config outside.
  const sandboxConfigPath = componentIsTheme ? `/${configFileName}` : `${componentSandboxDirectory}/${configFileName}`;
  const sandboxTestDirectory = componentIsTheme ? `${componentSandboxDirectory}/${MANAGED_DEFAULT_SUITE_TEST_DIRECTORY}` : MANAGED_DEFAULT_SUITE_TEST_DIRECTORY;
  await writeFile(hostConfigPath, [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<phpunit>',
    '  <testsuites>',
    '    <testsuite name="default">',
    `      <directory suffix="Test.php">${sandboxTestDirectory}</directory>`,
    '    </testsuite>',
    '  </testsuites>',
    '</phpunit>',
    '',
  ].join('\n'));
  // Mutates the shared suite object so every later consumer -- the recipe
  // profile, the artifact provenance -- sees exactly the same config a
  // declared suite would carry. `readSuiteMembership` still treats this
  // as a config to try reading from the host filesystem, where it does not
  // exist (it is sandbox-mounted, not plugin-relative); that failure is caught
  // there exactly as an unreadable declared config already is, so
  // `readSuiteMembership` falls through to its existing `known: false`
  // passthrough unchanged. That is deliberate: this suite's changed-file scope
  // keeps behaving exactly as it did with no config at all, which is the
  // dimension this fix does not touch.
  suite.config = sandboxConfigPath;
  return { source: hostConfigPath, target: sandboxConfigPath, mode: 'readonly' };
}

// Walk `pluginDirectory` for the files a membership rule declares, using the
// exact matcher `suiteDeclaresFile` already applies to changed-file scoping,
// so "does this suite have anything to run" and "does this suite declare this
// file" never disagree.
async function findDeclaredTestFiles(pluginDirectory, membership) {
  const matches = [];
  async function walk(currentDirectory) {
    let entries;
    try {
      entries = await readdir(currentDirectory, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const entryPath = path.join(currentDirectory, entry.name);
      if (entry.isDirectory()) {
        await walk(entryPath);
        continue;
      }
      if (!entry.isFile()) {
        continue;
      }
      const relative = path.relative(pluginDirectory, entryPath).split(path.sep).join('/');
      if (suiteDeclaresFile(membership, relative)) {
        matches.push(relative);
      }
    }
  }
  for (const directoryRule of membership.directories) {
    await walk(path.join(pluginDirectory, directoryRule.path));
  }
  return matches;
}

// Decide whether a bootstrap actually loads WordPress.
//
// Comments are stripped first. A bootstrap that only *mentions* WP_UnitTestCase
// while explaining that it deliberately avoids it would otherwise be read as a
// WordPress bootstrap, which misclassifies a standalone suite and, since #2788,
// rejects a correct `host` declaration with a diagnostic that is itself wrong.
function bootstrapLoadsWordPress(source) {
  const code = source
    .replace(/\/\*[\s\S]*?\*\//g, ' ')
    .replace(/(^|[^:])\/\/[^\n]*/g, '$1 ')
    .replace(/(^|\n)\s*#[^\n]*/g, '$1 ');
  return /WP_UnitTestCase|wp-load\.php|WP_TESTS_DIR|wp-tests-config/i.test(code);
}

// Fail a declared runtime that contradicts what the suite's config bootstraps.
//
// Inference alone is what produced seven silently-failing suites rather than
// one clear error, so the declaration wins and inference is used only to say
// when the two disagree. A config whose bootstrap cannot be read is left alone:
// absence of evidence is not a mismatch.
async function assertSuiteRuntimesMatchConfigs(suites, pluginDirectory, bootstrapMode) {
  // Under managed bootstrap the extension supplies WordPress itself, so a
  // config's own bootstrap attribute says nothing about whether the suite runs
  // with WordPress. Inferring from it there rejects correct declarations: a
  // sandbox suite legitimately points at a WordPress-free bootstrap and lets
  // the runner provide the rest.
  if (bootstrapMode === 'managed') {
    return;
  }
  const problems = [];
  for (const suite of suites) {
    if (!suite.name || !suite.config) {
      continue;
    }
    const environment = await inferSuiteEnvironment(suite.config, pluginDirectory);
    if (environment === '') {
      continue;
    }
    if (suite.runtime === 'host' && environment === 'wordpress-integration') {
      problems.push(`"${suite.name}" is declared runtime "host" but ${suite.config} bootstraps WordPress; declare it as "sandbox".`);
    }
    if (suite.runtime === 'sandbox' && environment === 'standalone-php') {
      problems.push(`"${suite.name}" is declared runtime "sandbox" but ${suite.config} bootstraps without WordPress; declare it as "host".`);
    }
  }
  if (problems.length > 0) {
    throw new Error(`wp_codebox_phpunit_suites declares runtimes that contradict their configs:\n  ${problems.join('\n  ')}`);
  }
}

// Read a config's bootstrap to tell a WordPress suite from a standalone one.
//
// Returns an empty string when the config or its bootstrap cannot be read, or
// when the config declares no bootstrap at all, so an unreadable file never
// becomes a false mismatch.
async function inferSuiteEnvironment(config, pluginDirectory) {
  const hostConfig = path.isAbsolute(config) ? config : path.join(pluginDirectory, config);
  try {
    const xml = await readFile(hostConfig, 'utf8');
    const bootstrap = xml.match(/\bbootstrap\s*=\s*["\']([^"\']+)["\']/i)?.[1] || '';
    if (!bootstrap) {
      return '';
    }
    const source = await readFile(path.resolve(path.dirname(hostConfig), bootstrap), 'utf8');
    return bootstrapLoadsWordPress(source) ? 'wordpress-integration' : 'standalone-php';
  } catch {
    return '';
  }
}

async function resolvePhpunitProfile(configuration, pluginDirectory, configOverride) {
  let configured = '';
  if (typeof configOverride === 'string' && configOverride !== '') {
    configured = configOverride;
  } else if (typeof configuration.wp_codebox_phpunit_config === 'string') {
    configured = configuration.wp_codebox_phpunit_config;
  }
  let config = configured;
  let hostConfig = '';
  if (configured) {
    hostConfig = path.isAbsolute(configured) ? configured : path.join(pluginDirectory, configured);
  } else if (defaultPhpunitConfig) {
    config = `${componentSandboxDirectory}/${defaultPhpunitConfig}`;
    hostConfig = path.join(pluginDirectory, defaultPhpunitConfig);
  }
  const testRoot = configuration.wp_codebox_phpunit_test_root || `${componentSandboxDirectory}/tests`;
  const cwd = configuration.wp_codebox_phpunit_cwd || componentSandboxDirectory;
  let environment = 'wordpress-integration';
  let bootstrap = '';
  if (hostConfig) {
    try {
      const xml = await readFile(hostConfig, 'utf8');
      bootstrap = xml.match(/\bbootstrap\s*=\s*["']([^"']+)["']/i)?.[1] || '';
      if (bootstrap) {
        const bootstrapPath = path.resolve(path.dirname(hostConfig), bootstrap);
        // An unreadable bootstrap is not evidence that the suite is standalone.
        const source = await readFile(bootstrapPath, 'utf8');
        environment = bootstrapLoadsWordPress(source) ? 'wordpress-integration' : 'standalone-php';
      }
    } catch {}
  }
  return { config, testRoot, cwd, environment, hostConfig, bootstrap };
}
function resolvePhpunitBootstrap(configuration, profile) {
  const requestedMode = configuration.wp_codebox_phpunit_bootstrap_mode || 'auto';
  if (!['auto', 'managed', 'project'].includes(requestedMode)) {
    throw new Error(`Unsupported WP Codebox PHPUnit bootstrap mode: ${requestedMode}`);
  }
  let mode = requestedMode;
  if (requestedMode === 'auto') {
    mode = profile.bootstrap ? 'project' : 'managed';
  }
  const override = typeof configuration.wp_codebox_phpunit_project_bootstrap === 'string'
    ? configuration.wp_codebox_phpunit_project_bootstrap.trim()
    : '';
  return {
    mode,
    projectBootstrap: mode === 'project' ? override : '',
  };
}
function phpunitAutoloadOptions(mode) {
  // Do not let the harness polyfills pin PHPUnit classes before the project
  // autoloader runs. Keep the empty string even though clean() drops it.
  return mode === 'project' && projectPhpunit
    ? { autoloadFile: '', projectAutoloadFile: `${componentSandboxDirectory}/vendor/autoload.php` }
    : { autoloadFile: '/wp-codebox-vendor/autoload.php', projectAutoloadFile: undefined };
}
async function persistRecipeEvidence(artifactDirectory, recipeOptions, generatedRecipePath, profile, plan) {
  const projectAutoload = Boolean(recipeOptions.projectAutoloadFile);
  const phpunit = {
    config: profile.config,
    source: projectAutoload ? 'project' : 'harness',
    major: projectAutoload ? projectPhpunit.major : HARNESS_PHPUNIT_MAJOR,
    cwd: profile.cwd,
    test_root: profile.testRoot,
    environment: profile.environment,
    bootstrap_mode: recipeOptions.bootstrapMode,
    project_bootstrap: recipeOptions.projectBootstrap || null,
    passthrough_args: recipeOptions.phpunitArgs,
    extra_mounts: recipeOptions.mounts,
  };
  const sourceRefs = [{ slug, source: root, source_subpath: subpath || null }, ...dependencies.map((dependency) => ({ slug: dependency.slug, source: dependency.source }))];
  const wpCodeboxArgv = wpCodeboxCommand();
  const wpCodeboxCli = wpCodeboxArgv[wpCodeboxArgv.length - 1];
  await Promise.all([
    copyFile(generatedRecipePath, path.join(artifactDirectory, 'wp-codebox-phpunit-recipe.json')),
    writeFile(path.join(artifactDirectory, 'wp-codebox-phpunit-recipe-options.json'), `${JSON.stringify(recipeOptions, null, 2)}\n`),
    writeFile(path.join(artifactDirectory, 'wp-codebox-phpunit-profile.json'), `${JSON.stringify({ wordpress: { topology }, phpunit }, null, 2)}\n`),
    writeFile(path.join(artifactDirectory, 'wp-codebox-phpunit-provenance.json'), `${JSON.stringify({ source_refs: sourceRefs, activation: { target_load_mode: plan.targetLoadMode, order: plan.order.map((entry) => ({ ...entry, activate: true })) }, scope: { selected_test_file: selectedTestFile || null, changed_test_files: changedTestFiles, changed_test_files_sandbox: changedTestFileScope.sandbox, changed_test_files_by_suite: Object.fromEntries([...suiteChangedScopeBySuite].map(([suite, suiteScope]) => [suite.name || 'default', suiteScope.sandbox])), orphaned_changed_test_files: orphanedChangedTestFiles }, wp_codebox: { cli_bin: wpCodeboxCli, resolved_cli_path: wpCodeboxCli, command: wpCodeboxArgv } }, null, 2)}\n`),
  ]);
}
function runScript(script, args, env) {
  const result = spawnSync('bash', [path.join(scriptDirectory, script), ...args], { cwd: componentPath, env: { ...environmentWithoutDatabaseAdministration(), ...env }, encoding: 'utf8', stdio: 'inherit' });
  if (result.error) {
    throw result.error;
  }
  if (result.status !== 0) {
    throw new Error(`${script} failed with exit code ${result.status ?? 1}`);
  }
}
