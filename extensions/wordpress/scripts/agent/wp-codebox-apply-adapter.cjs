#!/usr/bin/env node
'use strict';

/**
 * External dependencies
 */
const fs = require('node:fs');

/**
 * Internal dependencies
 */
const { applyApprovedWpCodeboxArtifact } = require('../../lib/wp-codebox-apply-adapter');

function argValue(name) {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] : '';
}

function usage() {
  process.stderr.write('Usage: wp-codebox-apply-adapter.cjs (--preflight <preflight.json> | --bundle <artifact-dir> --approved-file <sandbox-path> | --request <apply-request.json>) --worktree <path> [--wp-cli <wp>] [--patch-strip <n>]\n');
  process.exit(1);
}

const requestPath = argValue('--request');
const preflightPath = argValue('--preflight');
const bundlePath = argValue('--bundle');
const worktreePath = argValue('--worktree');
const patchStripValue = argValue('--patch-strip');
const wpCli = argValue('--wp-cli');
const approvedFiles = [];

for (let index = 0; index < process.argv.length; index += 1) {
  if (process.argv[index] === '--approved-file' && process.argv[index + 1]) {
    approvedFiles.push(process.argv[index + 1]);
  }
}

if (!worktreePath || (!requestPath && !preflightPath && (!bundlePath || approvedFiles.length === 0))) {
  usage();
}

try {
  const applyRequest = requestPath ? JSON.parse(fs.readFileSync(requestPath, 'utf8')) : undefined;
  const preflight = preflightPath ? JSON.parse(fs.readFileSync(preflightPath, 'utf8')) : undefined;
  const result = applyApprovedWpCodeboxArtifact({
    applyRequest,
    preflight,
    bundlePath,
    worktreePath,
    approvedFiles,
    wpCli,
    patchStrip: patchStripValue ? Number(patchStripValue) : undefined,
  });
  process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
} catch (error) {
  process.stderr.write(`${error instanceof Error ? error.message : String(error)}\n`);
  process.exit(1);
}
