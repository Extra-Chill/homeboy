import { readdirSync, statSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import path from 'node:path';

export const HARNESS_PHPUNIT_MAJOR = 9; // The WordPress harness locks PHPUnit to 9.6.

const unversionedConfigs = ['phpunit.xml', 'phpunit.xml.dist'];
const versionedConfig = /^phpunit\.([1-9][0-9]*)\.xml(?:\.dist)?$/;

export function isPhpunitConfigName(name) {
  return unversionedConfigs.includes(name) || versionedConfig.test(name);
}

function isFile(directory, name) {
  try { return statSync(path.join(directory, name)).isFile(); } catch { return false; }
}

// With no major limit this also answers whether a project declares PHPUnit
// before dependencies are materialized, as in the router's inventory phase.
export function discoverPhpunitConfig(directory, maximumMajor = Infinity) {
  const unversioned = unversionedConfigs.find((name) => isFile(directory, name));
  if (unversioned) {
    return unversioned;
  }
  let names;
  try { names = readdirSync(directory); } catch { return ''; }
  let selected = '';
  let selectedMajor = 0;
  for (const name of names) {
    const match = versionedConfig.exec(name);
    if (!match) {
      continue;
    }
    const major = Number(match[1]);
    if (major <= maximumMajor && (major > selectedMajor || (major === selectedMajor && !name.endsWith('.dist'))) && isFile(directory, name)) {
      selected = name;
      selectedMajor = major;
    }
  }
  return selected;
}

async function readJson(file) {
  try { return JSON.parse(await readFile(file, 'utf8')); } catch { return null; }
}

function versionMajor(version) {
  return Number(/^v?(\d+)\./i.exec(version || '')?.[1]) || null;
}

export async function detectProjectPhpunit(directory) {
  const vendor = path.join(directory, 'vendor');
  const installed = await readJson(path.join(vendor, 'composer', 'installed.json'));
  const packages = Array.isArray(installed) ? installed : installed?.packages;
  const installedPackage = Array.isArray(packages) ? packages.find((pkg) => pkg?.name === 'phpunit/phpunit') : undefined;
  const installedMajor = versionMajor(installedPackage?.version_normalized) ?? versionMajor(installedPackage?.version);
  if (installedMajor !== null) {
    return { major: installedMajor };
  }

  const packagePath = path.join(vendor, 'phpunit', 'phpunit');
  const manifest = await readJson(path.join(packagePath, 'composer.json'));
  if (!installedPackage && manifest?.name !== 'phpunit/phpunit') {
    return null;
  }
  let major = versionMajor(manifest?.version);
  if (major === null) {
    // PHPUnit's own composer.json often omits version. Read the release
    // literal from the installed package rather than executing project PHP.
    try {
      const source = await readFile(path.join(packagePath, 'src', 'Runner', 'Version.php'), 'utf8');
      major = versionMajor(/new (?:VersionId|Version)\(['"]([^'"]+)['"]/.exec(source)?.[1]);
    } catch {}
  }
  return { major };
}
