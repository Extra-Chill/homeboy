import { availableParallelism, freemem } from 'node:os';
import { readFile } from 'node:fs/promises';
import path from 'node:path';

const MIN_FILES_PER_PART = 8;
const MAX_PARTS = 4;
const BYTES_PER_SANDBOX = 1024 ** 3;

async function readKernelFile(file) {
  try { return await readFile(file, 'utf8'); } catch (error) {
    if (['ENOENT', 'ENOTDIR'].includes(error.code)) return '';
    throw error;
  }
}

async function jobCgroupDirectories() {
  if (process.platform !== 'linux') return [];
  const group = (await readKernelFile('/proc/self/cgroup')).match(/^0::(\/.*)$/m)?.[1];
  if (!group || group.split('/').includes('..')) return [];
  const mount = '/sys/fs/cgroup';
  // An unlimited job cgroup still inherits its service and slice limits.
  const directories = [];
  for (let dir = path.join(mount, group); ; dir = path.dirname(dir)) {
    directories.push(dir);
    if (dir === mount) return directories;
  }
}

export async function jobCpuAllowance(directories) {
  try {
    directories ??= await jobCgroupDirectories();
    if (!directories.length) return 1;
    let cpus = availableParallelism(); // Inherits the job's CPU affinity mask.
    for (const dir of directories) {
      const [quota, period] = (await readKernelFile(path.join(dir, 'cpu.max'))).trim().split(/\s+/).map(Number);
      if (quota > 0 && period > 0) cpus = Math.min(cpus, Math.floor(quota / period));
    }
    return Math.max(1, cpus);
  } catch {
    return 1; // No reliable estimate of the job's CPU allowance.
  }
}

export async function sandboxSlots() {
  try {
    const directories = await jobCgroupDirectories();
    if (!directories.length) return 1;
    let memory = freemem();
    const available = (await readKernelFile('/proc/meminfo')).match(/^MemAvailable:\s+(\d+) kB/m);
    if (available) memory = Number(available[1]) * 1024;
    for (const dir of directories) {
      const limit = Number.parseInt(await readKernelFile(path.join(dir, 'memory.max')), 10);
      const used = Number.parseInt(await readKernelFile(path.join(dir, 'memory.current')), 10);
      if (Number.isFinite(limit) && Number.isFinite(used)) memory = Math.min(memory, limit - used);
    }
    return Math.max(1, Math.min(await jobCpuAllowance(directories), Math.floor(memory / BYTES_PER_SANDBOX)));
  } catch {
    return 1; // No reliable estimate of the job's resource limits.
  }
}

export async function parallelParts(files, slots, sourcePath, readTimings) {
  const count = Math.min(MAX_PARTS, slots, Math.floor(files.length / MIN_FILES_PER_PART));
  if (count < 2) return [];
  if (new Set(files).size !== files.length) {
    throw new Error('Canonical PHPUnit selection contains duplicate files');
  }

  // Both annotations and attributes can declare dependencies. Treat any Depends
  // annotation/attribute conservatively rather than guessing its target.
  const eligible = await Promise.all(files.map(async (file) => {
    const source = sourcePath(file);
    if (!source) return false;
    let php;
    try { php = await readFile(source, 'utf8'); } catch { return false; }
    return !/@depends\b|\bDepends(?:External|OnClass|OnClassUsingDeepClone|OnClassUsingShallowClone|UsingDeepClone|UsingShallowClone)?\s*\(|\bflock\s*\(/i.test(php);
  }));
  if (eligible.includes(false)) return [];

  const times = await readTimings?.();
  const measured = files.map((file) => times?.get(file));
  const known = measured.filter((seconds) => seconds !== undefined);
  const estimate = known.length ? known.reduce((sum, seconds) => sum + seconds, 0) / known.length : 1;
  const weights = measured.map((seconds) => seconds ?? estimate);
  // Split at the boundary closest to each remaining time share, leaving
  // at least one file for each subsequent part. Slicing preserves discovery order.
  let remaining = weights.reduce((sum, seconds) => sum + seconds, 0);
  const parts = [];
  let start = 0;
  for (let left = count; left > 1; left--) {
    const target = remaining / left;
    let end = start + 1;
    let seconds = weights[start];
    while (end <= files.length - left && seconds + weights[end] / 2 <= target) {
      seconds += weights[end++];
    }
    parts.push(files.slice(start, end));
    start = end;
    remaining -= seconds;
  }
  return [...parts, files.slice(start)];
}
