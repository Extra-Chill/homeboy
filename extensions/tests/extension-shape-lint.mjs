#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';

const rootDir = process.env.HOMEBOY_EXTENSION_ROOT
  ? path.resolve(process.env.HOMEBOY_EXTENSION_ROOT)
  : path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');

const extensionIds = new Set([
  'cloudflare-workers',
  'discord',
  'go',
  'managed-preview',
  'nodejs',
  'rust',
  'ssh-checkout-deploy',
  'windows-vm',
  'swift',
  'webhook',
  'wordpress',
]);

const standardDiscoveryMarkers = {
  go: [{ all: ['go.mod'] }],
  nodejs: [{ all: ['package.json'] }],
  rust: [{ all: ['Cargo.toml'] }],
  swift: [{ any: ['Package.swift', 'project.yml', '*.xcodeproj', '*.xcworkspace'] }],
  wordpress: [{ all: ['*.php'] }, { all: ['style.css', 'functions.php'] }],
};

const rootManifest = readJson(path.join(rootDir, 'homeboy-extension-root.json')) || {};

const allowedTopLevelDirs = new Set([
  '.git',
  '.github',
  // Self-checks CI checks out Homeboy core here (HOMEBOY_CORE_DIR).
  '.ci',
  '.claude',
  '.datamachine',
  'defaults',
  'docs',
  'scripts',
  'tests',
  ...extensionIds,
  ...(Array.isArray(rootManifest.shared_assets) ? rootManifest.shared_assets : []),
]);

const failures = [];

function fail(message) {
  failures.push(message);
}

function readJson(file) {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch (error) {
    fail(`${path.relative(rootDir, file)} must parse as JSON: ${error.message}`);
    return null;
  }
}

function fileExists(file) {
  return fs.existsSync(file) && fs.statSync(file).isFile();
}

function assertRelativeFile(extensionId, relativePath, source) {
  if (!relativePath || path.isAbsolute(relativePath) || relativePath.includes('{{')) {
    return;
  }

  const target = path.join(rootDir, extensionId, relativePath);
  if (!fileExists(target)) {
    fail(`${extensionId}: ${source} references missing file ${relativePath}`);
  }
}

function walk(value, visit, keyPath = []) {
  if (Array.isArray(value)) {
    value.forEach((item, index) => {
      const itemPath = [...keyPath, String(index)];
      visit(String(index), item, itemPath);
      walk(item, visit, itemPath);
    });
    return;
  }

  if (!value || typeof value !== 'object') {
    return;
  }

  for (const [key, item] of Object.entries(value)) {
    visit(key, item, [...keyPath, key]);
    walk(item, visit, [...keyPath, key]);
  }
}

function extractExtensionPathCommands(command) {
  if (typeof command !== 'string') {
    return [];
  }

  const matches = [];
  const pattern = /\{\{extension_path\}\}\/([^"'\s]+)/g;
  let match;
  while ((match = pattern.exec(command)) !== null) {
    matches.push(match[1]);
  }
  return matches;
}

function isStringArray(value) {
  return Array.isArray(value) && value.every((item) => typeof item === 'string' && item.length > 0);
}

function hasDuplicates(values) {
  return new Set(values).size !== values.length;
}

function validateDiscoveryMarkers(extensionId, markers) {
  if (!Array.isArray(markers) || markers.length === 0) {
    fail(`${extensionId}: provides.discovery_markers must be a non-empty array`);
    return;
  }

  for (const [index, marker] of markers.entries()) {
    if (!marker || typeof marker !== 'object' || Array.isArray(marker)) {
      fail(`${extensionId}: discovery_markers.${index} must be an object`);
      continue;
    }
    if (Object.keys(marker).some((key) => key !== 'all' && key !== 'any')) {
      fail(`${extensionId}: discovery_markers.${index} may only contain all and any`);
    }
    if ((!Array.isArray(marker.all) || marker.all.length === 0) && (!Array.isArray(marker.any) || marker.any.length === 0)) {
      fail(`${extensionId}: discovery_markers.${index} must contain a non-empty all or any list`);
    }
    for (const field of ['all', 'any']) {
      if (marker[field] !== undefined && !isStringArray(marker[field])) {
        fail(`${extensionId}: discovery_markers.${index}.${field} must be an array of non-empty strings`);
      }
    }
  }
}

function validateComposition(extensionId, composition) {
  if (!composition || typeof composition !== 'object' || Array.isArray(composition)) {
    fail(`${extensionId}: composition must be an object`);
    return;
  }

  if (!isStringArray(composition.includes)) {
    fail(`${extensionId}: composition.includes must be an array of non-empty strings`);
  } else if (hasDuplicates(composition.includes)) {
    fail(`${extensionId}: composition.includes must not contain duplicates`);
  }

  const includes = Array.isArray(composition.includes) ? composition.includes : [];
  for (const includedExtension of includes) {
    if (!extensionIds.has(includedExtension)) {
      fail(`${extensionId}: composition.includes references unknown extension ${includedExtension}`);
    }
  }

  for (const retired of ['optional', 'conflicts', 'roles']) {
    if (composition[retired] !== undefined) {
      fail(`${extensionId}: composition.${retired} is retired and read by nothing — remove it`);
    }
  }
}

function validateToolchainReadiness(extensionId, probes) {
  if (probes === undefined) {
    return;
  }

  if (!Array.isArray(probes)) {
    fail(`${extensionId}: toolchain_readiness must be an array`);
    return;
  }

  const ids = new Set();
  for (const [index, probe] of probes.entries()) {
    const source = `${extensionId}: toolchain_readiness.${index}`;
    if (!probe || typeof probe !== 'object' || Array.isArray(probe)) {
      fail(`${source} must be an object`);
      continue;
    }
    const allowed = new Set(['id', 'capabilities', 'program', 'args', 'repair_command', 'diagnostic_env']);
    for (const key of Object.keys(probe)) {
      if (!allowed.has(key)) {
        fail(`${source}.${key} is unsupported; readiness probes use program and args, not shell command strings`);
      }
    }
    if (typeof probe.id !== 'string' || probe.id.length === 0) {
      fail(`${source}.id must be a non-empty string`);
    } else if (ids.has(probe.id)) {
      fail(`${source}.id must be unique`);
    } else {
      ids.add(probe.id);
    }
    if (typeof probe.program !== 'string' || probe.program.length === 0) {
      fail(`${source}.program must be a non-empty executable name or path`);
    }
    if (probe.args !== undefined && !isStringArray(probe.args)) {
      fail(`${source}.args must be an array of non-empty literal arguments`);
    }
    if (probe.capabilities !== undefined && (!isStringArray(probe.capabilities) || hasDuplicates(probe.capabilities))) {
      fail(`${source}.capabilities must be unique non-empty strings`);
    }
    if (probe.repair_command !== undefined && (typeof probe.repair_command !== 'string' || probe.repair_command.length === 0)) {
      fail(`${source}.repair_command must be a non-empty diagnostic string`);
    }
    if (probe.diagnostic_env !== undefined && (!isStringArray(probe.diagnostic_env) || probe.diagnostic_env.some((name) => !/^[A-Z_][A-Z0-9_]*$/.test(name)))) {
      fail(`${source}.diagnostic_env must contain environment variable names`);
    }
  }
}

function validateRustToolchainReadiness(manifest) {
  const expected = [{
    id: 'cargo-lint-toolchain',
    capabilities: ['lint'],
    program: 'cargo',
    args: ['--version'],
    repair_command: 'rustup default stable',
    diagnostic_env: ['PATH', 'CARGO_HOME', 'RUSTUP_HOME', 'RUSTUP_TOOLCHAIN'],
  }, {
    id: 'cargo-fmt-lint-toolchain',
    capabilities: ['lint'],
    program: 'cargo',
    args: ['fmt', '--version'],
    repair_command: 'rustup default stable',
    diagnostic_env: ['PATH', 'CARGO_HOME', 'RUSTUP_HOME', 'RUSTUP_TOOLCHAIN'],
  }];

  if (JSON.stringify(manifest.toolchain_readiness) !== JSON.stringify(expected)) {
    fail('rust: toolchain_readiness must declare the Cargo lint toolchain probe');
  }
}

function validateExtension(extensionId) {
  const extensionDir = path.join(rootDir, extensionId);
  const manifestPath = path.join(extensionDir, `${extensionId}.json`);
  const homeboyPath = path.join(extensionDir, 'homeboy.json');

  if (!fileExists(manifestPath)) {
    fail(`${extensionId}: missing ${extensionId}/${extensionId}.json`);
    return;
  }

  if (!fileExists(homeboyPath)) {
    fail(`${extensionId}: missing ${extensionId}/homeboy.json`);
    return;
  }

  const manifest = readJson(manifestPath);
  const metadata = readJson(homeboyPath);
  if (!manifest || !metadata) {
    return;
  }

  if (metadata.id !== extensionId) {
    fail(`${extensionId}: homeboy.json id must be ${extensionId}`);
  }

  if (manifest.id && manifest.id !== extensionId) {
    fail(`${extensionId}: manifest id must match directory id`);
  }

  if (Object.hasOwn(standardDiscoveryMarkers, extensionId)) {
    const markers = manifest.provides?.discovery_markers;
    validateDiscoveryMarkers(extensionId, markers);
    if (JSON.stringify(markers) !== JSON.stringify(standardDiscoveryMarkers[extensionId])) {
      fail(`${extensionId}: provides.discovery_markers must declare the standard project markers`);
    }
  }

  if (Object.hasOwn(standardDiscoveryMarkers, extensionId)) {
    validateComposition(extensionId, manifest.composition);
  }

  validateToolchainReadiness(extensionId, manifest.toolchain_readiness);

  if (extensionId === 'rust') {
    validateRustToolchainReadiness(manifest);
  }

  if (manifest.provides?.capabilities !== undefined) {
    fail(`${extensionId}: provides.capabilities is retired and read by nothing — remove it`);
  }

  for (const retired of ['validate', 'contract', 'crossref']) {
    if (manifest.scripts?.[retired] !== undefined) {
      fail(`${extensionId}: scripts.${retired} is retired and read by nothing — remove it`);
    }
  }

  validateScriptReferences(extensionId, manifest);
}

function validateScriptReferences(packageDir, manifest) {
  for (const [scriptName, scriptPath] of Object.entries(manifest.scripts || {})) {
    if (typeof scriptPath === 'string') {
      assertRelativeFile(packageDir, scriptPath, `scripts.${scriptName}`);
    }
  }

  walk(manifest, (key, value, keyPath) => {
    if (typeof value !== 'string') {
      return;
    }
    const source = keyPath.join('.');
    if (key === 'extension_script' || key === 'detect_script' || (key === 'script' && value.startsWith('scripts/'))) {
      assertRelativeFile(packageDir, value, source);
    }
    for (const relativePath of extractExtensionPathCommands(value)) {
      assertRelativeFile(packageDir, relativePath, source);
    }
  });
}

function validateRuntimePackage(packageDir) {
  const manifest = readJson(path.join(rootDir, packageDir, 'package.json'));
  if (!manifest) {
    return;
  }
  if (typeof manifest.main === 'string') {
    assertRelativeFile(packageDir, manifest.main, 'main');
  }
  for (const [name, target] of Object.entries(manifest.exports || {})) {
    if (typeof target === 'string') {
      assertRelativeFile(packageDir, target, `exports.${name}`);
    }
  }
  for (const file of manifest.files || []) {
    assertRelativeFile(packageDir, file, 'files');
  }
}

// Homeboy adds only `homeboy.json` to a consumer repository (Extra-Chill/homeboy#16143).
// Extensions must declare consumer configuration as homeboy.json extension
// settings, never as a second Homeboy-named file in the consumer repo. This rule
// scans every extension text file for Homeboy-named declaration files.
const homeboyNamedFilePattern = /(?<![A-Za-z0-9_-])(?:\.homeboy\/[A-Za-z0-9_.-]+\.(?:json|jsonc|ya?ml|toml)|\.?homeboy[-_][A-Za-z0-9_-]+\.(?:json|jsonc|ya?ml|toml))(?![A-Za-z0-9_])/g;

// Homeboy-named files that are not consumer-repo declarations.
const allowedHomeboyNamedFiles = new Map([
  ['homeboy-extension-root.json', 'this extension repository root manifest'],
  ['homeboy-artifact-manifest.json', 'runtime artifact Homeboy writes per invocation'],
  ['.homeboy-runtime-identity.json', 'managed runtime cache identity outside the consumer repo'],
]);

// Existing consumer-repo declaration readers awaiting migration to homeboy.json
// settings under Extra-Chill/homeboy#16143. Entries are pinned to the file that
// reads them, so new readers still fail. Do not add to this list.
const consumerFileMigrationDebt = new Map([
  ['wordpress/lib/wordpress-rest-fuzz-surface-discovery.js', new Set([
    '.homeboy/wordpress-fuzz-surfaces.json',
    '.homeboy/wordpress-rest-fuzz-surfaces.json',
    'homeboy-wordpress-fuzz-surfaces.json',
  ])],
]);

// Retired consumer-repo declaration contracts. Any mention fails outright.
const retiredConsumerFileContracts = [
  'homeboy/test-manifest/v1',
  'HOMEBOY_WORDPRESS_TEST_MANIFEST',
];

const scannedTextExtensions = new Set([
  '.sh', '.bash', '.js', '.mjs', '.cjs', '.ts', '.php', '.py', '.rs', '.go', '.swift',
  '.json', '.md', '.txt', '.yml', '.yaml', '.toml', '.ps1', '.xml',
]);

function listExtensionTextFiles(dir) {
  const files = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === 'node_modules' || entry.name === '.git' || entry.name === 'vendor' || entry.name === 'target') {
      continue;
    }
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      files.push(...listExtensionTextFiles(full));
    } else if (entry.isFile() && scannedTextExtensions.has(path.extname(entry.name))) {
      files.push(full);
    }
  }
  return files;
}

const scriptExtensions = new Set(['.sh', '.bash', '.js', '.mjs', '.cjs', '.php', '.py', '.ps1']);
const runtimePackageDir = 'wordpress/wp-codebox-runtime';

function validateScriptInventory(extensionId, files) {
  // A script can be declared in a manifest, invoked by another file, or
  // documented as a manual entry point. Its own contents and release history
  // are not evidence of a caller. Smoke tests have separate self-check wiring.
  const scripts = new Set();
  const byName = new Map();
  for (const file of files.keys()) {
    const relative = path.relative(path.join(rootDir, extensionId), file);
    const packageRelative = path.relative(path.join(rootDir, runtimePackageDir), file);
    if (!relative.startsWith(`scripts${path.sep}`) && !packageRelative.startsWith(`scripts${path.sep}`)) {
      continue;
    }
    const name = path.basename(file);
    const ext = path.extname(name);
    if (!scriptExtensions.has(ext) || /(?:[-.]smoke|\.test)\.[^.]+$|^test-publish-/.test(name)) {
      continue;
    }
    scripts.add(file);
    byName.set(name, [...(byName.get(name) || []), file]);
  }

  const referenced = new Set();
  for (const [file, text] of files) {
    if (/^changelog\.md$/i.test(path.basename(file))) {
      continue;
    }
    const names = [
      ...Array.from(text.matchAll(/[\w-]+(?:\.[\w-]+)+/g), ([name]) => name),
      // Node relative imports and Python imports can omit the extension.
      ...Array.from(text.matchAll(/["']\.{1,2}\/(?:[\w./-]+\/)?([\w-]+)["']/g), ([, stem]) => `${stem}.js`),
      ...Array.from(text.matchAll(/^\s*(?:from|import)\s+([\w]+)\b/gm), ([, stem]) => `${stem}.py`),
    ];
    for (const name of names) {
      for (const script of byName.get(name) || []) {
        if (script !== file) {
          referenced.add(script);
        }
      }
    }
  }
  for (const script of scripts) {
    if (!referenced.has(script)) {
      const relative = path.relative(path.join(rootDir, extensionId), script);
      fail(`${extensionId}: undeclared script ${relative}; reference it from its manifest or caller, document manual use, or remove it`);
    }
  }
}

function validateExtensionFiles(extensionId) {
  const extensionDir = path.join(rootDir, extensionId);
  if (!fs.existsSync(extensionDir)) {
    return;
  }
  const files = new Map(listExtensionTextFiles(extensionDir).map((file) => [file, fs.readFileSync(file, 'utf8')]));
  validateScriptInventory(extensionId, files);
  for (const [file, text] of files) {
    const relative = path.relative(rootDir, file).split(path.sep).join('/');
    for (const contract of retiredConsumerFileContracts) {
      if (text.includes(contract)) {
        fail(`${relative}: references retired consumer-repo declaration ${contract}; declare it in homeboy.json extension settings`);
      }
    }
    const debt = consumerFileMigrationDebt.get(relative) || new Set();
    const reported = new Set();
    for (const match of text.matchAll(homeboyNamedFilePattern)) {
      const name = match[0];
      const baseName = name.startsWith('.homeboy/') ? name : path.posix.basename(name);
      if (allowedHomeboyNamedFiles.has(baseName) || debt.has(name) || reported.has(name)) {
        continue;
      }
      reported.add(name);
      fail(`${relative}: reads or documents consumer-repo file ${name}; Homeboy adds only homeboy.json to a repository, so declare it in homeboy.json extension settings`);
    }
  }
}

for (const entry of fs.readdirSync(rootDir, { withFileTypes: true })) {
  if (entry.isDirectory() && !allowedTopLevelDirs.has(entry.name)) {
    fail(`undeclared top-level directory: ${entry.name}`);
  }
}

for (const extensionId of extensionIds) {
  validateExtension(extensionId);
  validateExtensionFiles(extensionId);
}

// The old agent-runtimes tree was retired. WP Codebox ships with WordPress.
validateRuntimePackage(runtimePackageDir);

if (failures.length > 0) {
  console.error('Extension shape lint failed:');
  for (const failure of failures) {
    console.error(`- ${failure}`);
  }
  process.exit(1);
}

console.log(`Extension shape lint passed for ${extensionIds.size} extensions.`);
