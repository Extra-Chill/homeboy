'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const { formatWpCodeboxPreflightFailure, preflightWpCodeboxCommand } = require('../lib/wp-codebox-runtime-selection');

function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'homeboy-codebox-version-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  return {
    missingPath: path.join(root, 'missing'),
    script(body) {
      const bin = path.join(root, 'wp-codebox');
      fs.writeFileSync(bin, `#!/bin/sh\n${body}\n`, { mode: 0o755 });
      return bin;
    },
  };
}

function checkFailure(result, cause) {
  assert.equal(result.ready, false);
  assert.equal(result.reason, 'wp_codebox_version_probe_failed');
  assert.equal(result.probe_cause, cause);
  return formatWpCodeboxPreflightFailure(result);
}

test('version probe timeout advises retry, not setup', (t) => {
  const bin = fixture(t).script('exec sleep 10');
  const result = preflightWpCodeboxCommand([bin], { timeoutMs: 50 });
  assert.doesNotMatch(result.remediation, /homeboy extension setup wordpress/);
  const message = checkFailure(result, 'timeout');
  assert.match(message, /timed out after 50 ms/);
  assert.match(message, /runner may be overloaded.+Retry/i);
  assert.doesNotMatch(message, /observed unavailable|homeboy extension setup wordpress/);
});

test('version probe terminated by a signal advises retry', (t) => {
  const bin = fixture(t).script('kill -TERM "$$"');
  const message = checkFailure(preflightWpCodeboxCommand([bin]), 'timeout');
  assert.match(message, /SIGTERM.+30000 ms budget/);
  assert.match(message, /Retry/);
});

test('missing executable reports a spawn error and setup advice', (t) => {
  const message = checkFailure(preflightWpCodeboxCommand([fixture(t).missingPath]), 'spawn_error');
  assert.match(message, /could not start.+ENOENT/);
  assert.match(message, /Run homeboy extension setup wordpress/);
});

test('non-zero exit reports status, bounded stderr, and setup advice', (t) => {
  const bin = fixture(t).script(`printf '%s\\n' 'broken CLI ${'x'.repeat(2048)} hidden-tail' >&2\nexit 1`);
  const message = checkFailure(preflightWpCodeboxCommand([bin]), 'nonzero_exit');
  assert.match(message, /exited with status 1.+stderr: "broken CLI/);
  assert.match(message, /Run homeboy extension setup wordpress/);
  assert.doesNotMatch(message, /hidden-tail/);
  assert.ok(message.length < 1000);
});

test('unparsable version reports bounded stdout instead of setup advice', (t) => {
  const bin = fixture(t).script(`printf '%s\\n' 'not a version ${'x'.repeat(2048)} hidden-tail'`);
  const message = checkFailure(preflightWpCodeboxCommand([bin]), 'unparsable_version');
  assert.match(message, /no parseable version.+stdout: "not a version/);
  assert.doesNotMatch(message, /hidden-tail|homeboy extension setup wordpress/);
  assert.ok(message.length < 1000);
});

test('valid version and descriptor pass exact-command preflight', (t) => {
  const descriptor = JSON.stringify({
    schema: 'wp-codebox/runtime-descriptor/v1',
    contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } },
  });
  const bin = fixture(t).script([
    'case "$*" in',
    '  "--version") echo "wp-codebox 99.0.0" ;;',
    `  "runtime descriptor --json") printf '%s\\n' '${descriptor}' ;;`,
    '  *) exit 1 ;;',
    'esac',
  ].join('\n'));
  const result = preflightWpCodeboxCommand([bin]);
  assert.equal(result.ready, true);
  assert.equal(result.selected.version, '99.0.0');
});
