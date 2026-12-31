import { spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { lstat, readFile, rename, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const MAX_REPORT_BYTES = 8 * 1024 * 1024;
const parser = fileURLToPath(new URL('./phpunit-junit-file-times.php', import.meta.url));

export async function phpunitTimingCache(directory, suiteIdentity, componentDirectory) {
  if (!path.isAbsolute(directory || '')) return null;
  if (!(await lstat(directory).catch(() => null))?.isDirectory()) return null;
  // A suite keeps its history when the discovery inputs or checkout path change.
  const key = createHash('sha256').update(JSON.stringify(suiteIdentity)).digest('hex');
  const entry = path.join(directory, `phpunit-timings-${key}.json`);
  const validTime = (seconds) => Number.isFinite(seconds) && seconds > 0;
  const componentFile = (file) => file.startsWith(`${componentDirectory}/`) && path.posix.normalize(file) === file;
  return {
    async read() {
      try {
        const { secondsByFile } = JSON.parse(await readRegularFile(entry));
        if (!secondsByFile || typeof secondsByFile !== 'object' || Array.isArray(secondsByFile)) return null;
        const entries = Object.entries(secondsByFile);
        if (entries.every(([file, seconds]) => componentFile(file) && validTime(seconds))
          && Number.isFinite(entries.reduce((sum, [, seconds]) => sum + seconds, 0))) return new Map(entries);
      } catch {}
      return null;
    },
    async write(artifactDirectories, signal) {
      const times = new Map();
      for (const artifactDirectory of artifactDirectories) {
        if (signal.aborted) return;
        const entries = await junitFileTimes(artifactDirectory);
        if (!entries) return;
        for (const [file, seconds] of entries) {
          if (componentFile(file) && validTime(seconds)) times.set(file, (times.get(file) || 0) + seconds);
        }
      }
      // Replace the snapshot, rather than merging entries for files that may
      // no longer belong to the suite.
      const temporary = `${entry}.${randomUUID()}.tmp`;
      try {
        if (signal.aborted) return;
        await writeFile(temporary, JSON.stringify({ secondsByFile: Object.fromEntries(times) }), { flag: 'wx', mode: 0o600 });
        if (!signal.aborted) await rename(temporary, entry);
      } catch {
        // Timing history is advisory, including in read-only cache directories.
      } finally {
        await rm(temporary, { force: true }).catch(() => {});
      }
    },
  };
}

async function readRegularFile(file) {
  const info = await lstat(file);
  if (!info.isFile() || info.size > MAX_REPORT_BYTES) throw new Error('Invalid PHPUnit timing input');
  return readFile(file, 'utf8');
}

async function junitFileTimes(artifactDirectory) {
  try {
    const input = await readRegularFile(path.join(artifactDirectory, 'files', 'phpunit', '.wp-codebox-junit.xml'));
    const result = spawnSync('php', ['-n', '-d', 'display_errors=stderr', '-d', 'extension=dom', parser], {
      input, encoding: 'utf8', timeout: 5000, maxBuffer: MAX_REPORT_BYTES,
    });
    if (result.status === 0) return JSON.parse(result.stdout);
  } catch {}
  return null;
}
