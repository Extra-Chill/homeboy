import { availableParallelism, freemem } from 'node:os';
import { readFile } from 'node:fs/promises';
import path from 'node:path';

const MIN_FILES_PER_PART = 8;
const BYTES_PER_SANDBOX = 1024 ** 3;

async function readKernelFile(file) {
  try { return await readFile(file, 'utf8'); } catch (error) {
    if (['ENOENT', 'ENOTDIR'].includes(error.code)) return '';
    throw error;
  }
}

export async function sandboxSlots() {
  let cpus = availableParallelism(); // Inherits the job's CPU affinity mask.
  let memory = freemem();
  if (process.platform !== 'linux') return 1;
  try {
    const available = (await readKernelFile('/proc/meminfo')).match(/^MemAvailable:\s+(\d+) kB/m);
    if (available) memory = Number(available[1]) * 1024;
    const group = (await readKernelFile('/proc/self/cgroup')).match(/^0::(\/.*)$/m)?.[1];
    if (!group || group.split('/').includes('..')) return 1;
    const mount = '/sys/fs/cgroup';
    // Both CPU and memory limits are hierarchical. An unlimited job cgroup
    // still inherits the limits of its service and slice.
    for (let dir = path.join(mount, group); ; dir = path.dirname(dir)) {
      const [quota, period] = (await readKernelFile(path.join(dir, 'cpu.max'))).trim().split(/\s+/).map(Number);
      if (quota > 0 && period > 0) cpus = Math.min(cpus, Math.floor(quota / period));
      const limit = Number.parseInt(await readKernelFile(path.join(dir, 'memory.max')), 10);
      const used = Number.parseInt(await readKernelFile(path.join(dir, 'memory.current')), 10);
      if (Number.isFinite(limit) && Number.isFinite(used)) memory = Math.min(memory, limit - used);
      if (dir === mount) break;
    }
  } catch {
    return 1; // No reliable estimate of the job's resource limits.
  }
  return Math.max(1, Math.min(cpus, Math.floor(memory / BYTES_PER_SANDBOX)));
}

export async function parallelParts(files, slots, sourcePath, durationCache) {
  const count = Math.min(slots, Math.floor(files.length / MIN_FILES_PER_PART));
  if (count < 2) return [];
  if (new Set(files).size !== files.length) {
    throw new Error('Canonical PHPUnit selection contains duplicate files');
  }

  // Read existing PHPUnit timing history, never create a new cache. Both
  // annotations and attributes can declare dependencies. Treat any Depends
  // annotation/attribute conservatively rather than guessing its target.
  const weights = await Promise.all(files.map(async (file) => {
    const source = sourcePath(file);
    if (!source) return null;
    let php;
    try { php = await readFile(source, 'utf8'); } catch { return null; }
    if (/@depends\b|\bDepends(?:External|OnClass|OnClassUsingDeepClone|OnClassUsingShallowClone|UsingDeepClone|UsingShallowClone)?\s*\(|\bflock\s*\(/i.test(php)) return null;
    const classNames = [...php.matchAll(/\bclass\s+(\w+)/g)].map(([, name]) => name);
    return { file, classNames, namespace: php.match(/\bnamespace\s+([\w\\]+)\s*[;{]/)?.[1] };
  }));
  if (weights.includes(null)) return [];

  let times = {};
  try { times = JSON.parse(await readFile(durationCache, 'utf8'))?.times || {}; } catch {}
  const secondsByClass = new Map();
  for (const [id, seconds] of Object.entries(times)) {
    if (!Number.isFinite(seconds) || seconds <= 0 || !id.includes('::')) continue;
    const className = id.split('::', 1)[0];
    secondsByClass.set(className, (secondsByClass.get(className) || 0) + seconds);
  }
  for (const entry of weights) {
    entry.seconds = entry.classNames.reduce((sum, name) => sum + (secondsByClass.get(entry.namespace ? `${entry.namespace}\\${name}` : name) || 0), 0);
  }
  const known = weights.filter((entry) => entry.seconds > 0);
  const estimate = known.length ? known.reduce((sum, entry) => sum + entry.seconds, 0) / known.length : 1;
  for (const entry of weights) entry.seconds ||= estimate;
  weights.sort((a, b) => b.seconds - a.seconds || a.file.localeCompare(b.file));
  const bins = Array.from({ length: count }, () => ({ files: [], seconds: 0 }));
  for (const { file, seconds } of weights) {
    const bin = bins.reduce((a, b) => a.seconds <= b.seconds ? a : b);
    bin.files.push(file);
    bin.seconds += seconds;
  }
  const parts = bins.map((bin) => bin.files.sort());
  const assigned = new Set(parts.flat());
  if (parts.some((part) => !part.length) || parts.reduce((total, part) => total + part.length, 0) !== files.length
    || assigned.size !== files.length || files.some((file) => !assigned.has(file))) {
    throw new Error('PHPUnit parts do not partition the canonical selection');
  }
  return parts;
}
