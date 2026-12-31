import { constants } from 'node:fs';
import { access, lstat, readFile, readdir, rename, rm, writeFile } from 'node:fs/promises';
import { randomUUID, createHash } from 'node:crypto';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const hash = (value) => createHash('sha256').update(value).digest('hex');

export async function discoveryCache(directory, inputs, validResult) {
  const key = async () => {
    try {
      return hash(JSON.stringify(await inputs()));
    } catch {
      return null;
    }
  };
  if (!path.isAbsolute(directory || '')) return null;
  let inputKey;
  try {
    if (!(await lstat(directory)).isDirectory()) return null;
    await access(directory, constants.R_OK | constants.W_OK | constants.X_OK);
    inputKey = await key();
  } catch {
    return null;
  }
  if (!inputKey) return null;
  const entry = path.join(directory, `phpunit-${inputKey}.json`);
  const checksum = (result) => hash(JSON.stringify([inputKey, result]));
  return {
    async read() {
      try {
        if (!(await lstat(entry)).isFile()) return null;
        const { digest, result } = JSON.parse(await readFile(entry, 'utf8'));
        return validResult(result) && digest === checksum(result) ? result : null;
      } catch {
        return null;
      }
    },
    async write(result) {
      if (inputKey !== await key()) return;
      const temporary = `${entry}.${randomUUID()}.tmp`;
      try {
        await writeFile(temporary, JSON.stringify({ digest: checksum(result), result }), { flag: 'wx', mode: 0o600 });
        await rename(temporary, entry);
      } catch {
        await rm(temporary, { force: true }).catch(() => {});
      }
    },
  };
}

// Map only plain component-contained paths. Reject symlinks instead of
// assuming that the host and WP Codebox resolve them the same way.
export async function discoveryPath(root, relative, type) {
  if (!(await lstat(root)).isDirectory()) throw new Error('discovery root is not a directory');
  const segments = relative === '' ? [] : relative.split('/');
  if (segments.some((part) => !part || part === '.' || part === '..' || /[\\:\u0000-\u001f]/.test(part))) {
    throw new Error('ambiguous discovery path');
  }
  let current = root;
  for (const [i, part] of segments.entries()) {
    current = path.join(current, part);
    const info = await lstat(current);
    if ((i === segments.length - 1 && type === 'file') ? !info.isFile() : !info.isDirectory()) {
      throw new Error('unsupported discovery path type');
    }
  }
  await access(current, type === 'file' ? constants.R_OK : constants.R_OK | constants.X_OK);
  return current;
}

export async function discoveryDirectoryPaths(root, relative) {
  const entries = await readdir(await discoveryPath(root, relative, 'directory'), { withFileTypes: true });
  const paths = [];
  for (const entry of entries) {
    if (entry.name.includes('\uFFFD')) throw new Error('ambiguous discovery filename');
    const name = relative ? `${relative}/${entry.name}` : entry.name;
    if (entry.isDirectory()) {
      paths.push(`${name}/`, ...await discoveryDirectoryPaths(root, name));
    } else if (entry.isFile()) {
      paths.push(name);
    } else {
      throw new Error('unsupported discovery directory entry');
    }
  }
  return paths.sort();
}

export function discoveryXmlPaths(xml) {
  const script = fileURLToPath(new URL('./phpunit-discovery-input-paths.php', import.meta.url));
  const probe = spawnSync('php', ['-n', '-d', 'display_errors=stderr', '-d', 'extension=dom', script], { input: xml, encoding: 'utf8', timeout: 5000 });
  if (probe.status !== 0) throw new Error('cannot inspect PHPUnit config for cache reuse');
  return JSON.parse(probe.stdout);
}
