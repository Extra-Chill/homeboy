import { strict as assert } from 'node:assert';
import { spawnSync } from 'node:child_process';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const rig = 'wordpress-multisite-e2e';
const source = fileURLToPath(new URL('../', import.meta.url));
const schema = 'wp-codebox/recipe-run-artifact-pointer/v1';
const temporary = await mkdtemp(path.join(os.tmpdir(), 'multisite-bundle-contract-'));
const homeboy = process.env.HOMEBOY_RUNTIME_EXECUTABLE || process.env.HOMEBOY_BIN || 'homeboy';
const codebox = path.join(temporary, 'wp-codebox');
const artifacts = path.join(temporary, 'artifacts');
const env = {
  ...process.env,
  HOME: temporary,
  PWD: temporary,
  XDG_CONFIG_HOME: path.join(temporary, 'config'),
  HOMEBOY_DATA_DIR: path.join(temporary, 'data'),
  HOMEBOY_BIN: homeboy,
  HOMEBOY_ARTIFACT_ROOT: artifacts,
  HOMEBOY_WP_CODEBOX_BIN: codebox,
  HOMEBOY_SETTINGS_JSON: '{}',
  HOMEBOY_NO_UPDATE_CHECK: '1',
};

try {
  await writeFile(codebox, `#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');
const args = process.argv.slice(2);
if (args.includes('--version')) process.stdout.write('0.21.0');
else if (args.slice(-3).join(' ') === 'runtime descriptor --json') process.stdout.write(JSON.stringify({ schema: 'wp-codebox/runtime-descriptor/v1', readiness: { status: 'available', browserRuntime: { status: 'ready' } }, contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } } }));
else if (args[0] === 'recipe' && args[1] === 'validate') process.exitCode = 0;
else if (args[0] === 'recipe-run') {
  const root = args[args.indexOf('--artifacts') + 1];
  const success = process.env.FIXTURE_EXIT === '0';
  fs.mkdirSync(path.join(root, 'runs', 'fixture'), { recursive: true });
  const manifest = JSON.stringify({ schema: '${schema}', commandStatus: success ? 'completed' : 'failed' });
  fs.writeFileSync(path.join(root, 'manifest.json'), manifest);
  fs.writeFileSync(path.join(root, 'latest-runtime.json'), manifest);
  fs.writeFileSync(path.join(root, 'runs', 'fixture', 'diagnostics.json'), JSON.stringify({ success }));
  process.stdout.write(JSON.stringify({ success, schema: 'wp-codebox/recipe-run/v1' }));
  process.exitCode = Number(process.env.FIXTURE_EXIT);
} else process.exitCode = 99;
`, { mode: 0o755 });
  await mkdir(artifacts);
  await writeFile(path.join(artifacts, 'unrelated.txt'), 'not part of the bundle');
  for (const exit of [23, 0]) {
    const reportFile = path.join(temporary, 'rig-output.json');
    const resultFile = path.join(temporary, `codebox-result-${exit}.json`);
    const up = spawnSync(homeboy, ['--placement', 'local', 'rig', 'up', rig, '--source', source, '--output', reportFile], {
      cwd: temporary,
      env: { ...env, FIXTURE_EXIT: String(exit), HOMEBOY_NETWORK_E2E_RESULT_FILE: resultFile },
      encoding: 'utf8',
    });
    assert.equal(up.status, exit === 0 ? 0 : 1, up.error?.message || up.stderr || up.stdout);
    const { data: { payload } } = JSON.parse(await readFile(reportFile, 'utf8'));
    const index = JSON.parse(await readFile(payload.artifact_index.artifact_index_path, 'utf8'));
    const { run_id: runId, registered_artifact_refs: refs, failed_step_refs: failures, retrieval_commands: commands } = index;
    if (exit !== 0) {
      assert.match(failures[0].error, /exited 23\b/);
    } else {
      assert.equal(JSON.parse(await readFile(resultFile, 'utf8')).success, true);
    }
    assert.equal(refs.length, 1);
    assert.equal(refs[0].kind, 'wp_codebox_bundle');
    assert.equal(refs[0].schema, schema);
    assert.equal(refs[0].type, 'directory');
    assert.ok(commands.includes(`homeboy runs artifacts ${runId} --pull`));

    const listing = spawnSync(homeboy, ['runs', 'artifacts', runId, '--full'], { env, encoding: 'utf8' });
    assert.equal(listing.status, 0, listing.error?.message || listing.stderr);
    const { artifacts: records } = JSON.parse(listing.stdout).data.payload;
    const bundle = records.find((record) => record.id === refs[0].id);
    assert.equal(bundle.metadata_json.schema, schema);
    const manifest = JSON.parse(await readFile(path.join(bundle.path, 'manifest.json'), 'utf8'));
    assert.equal(manifest.commandStatus, exit === 0 ? 'completed' : 'failed');
    const diagnostic = JSON.parse(await readFile(path.join(bundle.path, 'runs', 'fixture', 'diagnostics.json'), 'utf8'));
    assert.equal(diagnostic.success, exit === 0);
    await assert.rejects(readFile(path.join(bundle.path, 'unrelated.txt')), { code: 'ENOENT' });
  }

  const unavailable = spawnSync(process.execPath, [path.join(source, 'run.mjs')], {
    cwd: temporary,
    env: {
      ...env,
      FIXTURE_EXIT: '23',
      HOMEBOY_BIN: path.join(temporary, 'missing-homeboy'),
      HOMEBOY_RIG_ARTIFACT_MANIFEST: path.join(temporary, 'manifest.json'),
    },
    encoding: 'utf8',
  });
  assert.equal(unavailable.status, 23, unavailable.error?.message || unavailable.stderr);
  assert.match(unavailable.stderr, /Could not register WP Codebox bundle/);
} finally {
  await rm(temporary, { recursive: true, force: true });
}

console.log('WordPress multisite E2E rig artifact registration passed.');
