#!/usr/bin/env node
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFile, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'homeboy-wp-codebox-install-overrides-'));
const manifestPath = path.join(tempDir, 'wordpress.json');
const cliPath = path.join(tempDir, 'wp-codebox-main-current', 'packages', 'cli', 'dist', 'index.js');
const coreModulePath = path.join(tempDir, 'wp-codebox-main-current', 'packages', 'runtime-core', 'dist', 'index.js');
const persistScript = path.join(rootDir, 'wordpress', 'scripts', 'build', 'persist-wp-codebox-overrides.mjs');
const env = { ...process.env, HOMEBOY_WP_CODEBOX_CLI: cliPath, WP_CODEBOX_CORE_MODULE: coreModulePath };
process.on('exit', () => fs.rmSync(tempDir, { recursive: true, force: true }));

fs.cpSync(path.join(rootDir, 'wordpress', 'wordpress.json'), manifestPath);
fs.mkdirSync(path.dirname(cliPath), { recursive: true });
fs.mkdirSync(path.dirname(coreModulePath), { recursive: true });
fs.writeFileSync(cliPath, '#!/usr/bin/env node\n');
fs.chmodSync(cliPath, 0o755);
fs.writeFileSync(coreModulePath, 'export {};\n');

const result = spawnSync(process.execPath, [persistScript, manifestPath], { env, encoding: 'utf8' });
assert.equal(result.status, 0, result.stderr || result.stdout);

const installedManifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
const installedSettings = Object.fromEntries(installedManifest.settings.map((setting) => [setting.id, setting.default]));
assert.equal(installedSettings.wp_codebox_bin, cliPath);
assert.equal(installedSettings.wp_codebox_core_module, coreModulePath);

// Machine mode must write the same override values to a flat, machine-scoped
// file without touching the tracked manifest, so setup in a linked extension
// source checkout cannot dirty wordpress.json with machine-local paths.
const manifestBefore = fs.readFileSync(manifestPath, 'utf8');
const stateDir = path.join(tempDir, 'state');
const machineOverridesPath = path.join(stateDir, 'machine-overrides.json');
const execFileAsync = promisify(execFile);
const runMachineWriter = (target) => execFileAsync(process.execPath,
	[persistScript, '--machine', target, manifestPath], { env, timeout: 30_000 });
const writes = await Promise.allSettled(Array.from({ length: 30 }, () => runMachineWriter(machineOverridesPath)));
for (const write of writes) {
	assert.equal(write.status, 'fulfilled', write.reason?.stderr || write.reason?.message);
}

const machineOverrides = JSON.parse(fs.readFileSync(machineOverridesPath, 'utf8'));
assert.deepEqual(machineOverrides, { wp_codebox_bin: cliPath, wp_codebox_core_module: coreModulePath });
assert.equal(fs.readFileSync(manifestPath, 'utf8'), manifestBefore, 'machine mode must not rewrite the manifest');
assert.deepEqual(fs.readdirSync(stateDir), ['machine-overrides.json']);

// Renaming a file over a directory must fail and leave no staging file.
const blockedTarget = path.join(stateDir, 'blocked');
fs.mkdirSync(blockedTarget);
await assert.rejects(runMachineWriter(blockedTarget), { stderr: /(?:EISDIR|ENOTDIR).*rename/ });
assert.deepEqual(fs.readdirSync(stateDir).sort(), ['blocked', 'machine-overrides.json']);
assert.deepEqual(fs.readdirSync(blockedTarget), []);

console.log('wp-codebox install overrides persist smoke passed');
