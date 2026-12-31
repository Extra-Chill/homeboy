'use strict';

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const {
  formatWpCodeboxPreflightFailure,
  preflightWpCodeboxCommand,
  preflightWpCodeboxRuntime,
} = require('../lib/wp-codebox-runtime-selection');

function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'homeboy-codebox-version-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  return {
    root,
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

function runtimeFixture(t, { managed = true, capabilities = ['wp-codebox/browser-contained-site-open/v1'] } = {}) {
  const { root: installDir } = fixture(t);
  const source = path.join(installDir, 'source');
  const bin = managed ? path.join(source, 'packages', 'cli', 'dist', 'index.js') : path.join(installDir, 'unmanaged.js');
  const cli = '// Stub WP Codebox CLI\n';
  const sourceSha = 'a'.repeat(40);
  fs.mkdirSync(path.dirname(bin), { recursive: true });
  fs.writeFileSync(bin, cli);
  if (managed) {
    fs.writeFileSync(path.join(source, '.homeboy-runtime-identity.json'), JSON.stringify({
      schema: 'homeboy/wp-codebox-managed-runtime-identity/v1',
      source_sha: sourceSha,
      cli_sha256: createHash('sha256').update(cli).digest('hex'),
      required_capabilities: capabilities,
    }));
  }
  const calls = [];
  const options = {
    env: { HOMEBOY_WP_CODEBOX_INSTALL_DIR: installDir },
    spawnSync(command, args) {
      if (command === 'git') {
        assert.deepEqual(args, ['-C', source, 'rev-parse', 'HEAD']);
        return { status: 0, stdout: `${sourceSha}\n` };
      }
      assert.equal(command, process.execPath);
      calls.push(args);
      if (args.at(-1) === '--version') {
        return { status: 0, stdout: 'wp-codebox 99.0.0' };
      }
      return {
        status: 0,
        stdout: JSON.stringify({
          schema: 'wp-codebox/runtime-descriptor/v1',
          contractManifest: { schemas: { runtimeBoundary: { browserContainedSiteOpen: 'wp-codebox/browser-contained-site-open/v1' } } },
        }),
      };
    },
  };
  return {
    bin,
    calls,
    preflights: {
      command: () => preflightWpCodeboxCommand([process.execPath, bin], options),
      runtime: () => preflightWpCodeboxRuntime(managed ? options : { ...options, bin }),
    },
  };
}

test('managed build with a valid identity is ready without a descriptor probe', async (t) => {
  const { bin, calls, preflights } = runtimeFixture(t);
  for (const [name, preflight] of Object.entries(preflights)) {
    await t.test(name, () => {
      const result = preflight();
      assert.equal(result.ready, true);
      assert.equal(result.selected.version, '99.0.0');
      assert.deepEqual(calls.splice(0), [[bin, '--version']]);
    });
  }
});

test('managed build with an invalid identity fails without a descriptor probe', async (t) => {
  for (const issue of ['changed CLI', 'missing capability']) {
    const { bin, calls, preflights } = runtimeFixture(t, issue === 'missing capability' ? { capabilities: [] } : {});
    if (issue === 'changed CLI') {
      fs.appendFileSync(bin, '// Changed after the build\n');
    }
    for (const [name, preflight] of Object.entries(preflights)) {
      await t.test(`${name}: ${issue}`, () => {
        const result = preflight();
        assert.equal(result.ready, false);
        assert.equal(result.reason, 'wp_codebox_managed_source_identity_invalid');
        assert.deepEqual(calls.splice(0), [[bin, '--version']]);
      });
    }
  }
});

test('unmanaged command is still checked through its descriptor', async (t) => {
  const { bin, calls, preflights } = runtimeFixture(t, { managed: false });
  for (const [name, preflight] of Object.entries(preflights)) {
    await t.test(name, () => {
      const result = preflight();
      assert.equal(result.ready, true);
      assert.equal(result.selected.version, '99.0.0');
      assert.deepEqual(calls.splice(0), [[bin, '--version'], [bin, 'runtime', 'descriptor', '--json']]);
    });
  }
});
