import assert from 'node:assert/strict';
import http from 'node:http';
import { once } from 'node:events';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const helper = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../scripts/notify.mjs');
const secretPath = '/hooks/secret-token-789';

function run(args, env = {}) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [helper, ...args], {
      env: { PATH: process.env.PATH, ...env },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk) => { stdout += chunk; });
    child.stderr.on('data', (chunk) => { stderr += chunk; });
    child.on('close', (code) => resolve({ code, stdout, stderr, result: JSON.parse(stdout) }));
  });
}

async function server(status = 204) {
  const requests = [];
  const instance = http.createServer((request, response) => {
    let body = '';
    request.on('data', (chunk) => { body += chunk; });
    request.on('end', () => {
      requests.push({ url: request.url, body: JSON.parse(body) });
      response.writeHead(status);
      response.end();
    });
  });
  instance.listen(0, '127.0.0.1');
  await once(instance, 'listening');
  return { instance, requests, url: `http://127.0.0.1:${instance.address().port}${secretPath}` };
}

const reportArgs = ['--run-id', 'deploy-1', '--status', 'deployed', '--title', 'Deployed to example.com',
  '--body', '- theme 1.0.0 → 1.1.0\n\n**Deployment log**\n• fix header (theme)'];
const payloadEnv = {
  HOMEBOY_NOTIFY_PAYLOAD_SCHEMA: 'homeboy/notification-payload/v1',
  HOMEBOY_NOTIFY_PAYLOAD: JSON.stringify({ links: [{ label: 'Run', url: 'https://ci.example/run/1', primary: true }] }),
};

// Delivers a Discord-compatible embed to the route's webhook without echoing it.
{
  const hook = await server();
  const { code, stdout, stderr, result } = await run([...reportArgs, '--route', 'deploys', '--transport', 'webhook.embed'],
    { HOMEBOY_WEBHOOK_URL_DEPLOYS: hook.url, ...payloadEnv });
  hook.instance.close();
  assert.equal(code, 0, stdout);
  assert.equal(result.status, 'delivered');
  assert.equal(hook.requests.length, 1);
  assert.deepEqual(hook.requests[0].body, {
    embeds: [{
      title: 'Deployed to example.com',
      description: '- theme 1.0.0 → 1.1.0\n\n**Deployment log**\n• fix header (theme)',
      color: 3066993,
      url: 'https://ci.example/run/1',
    }],
  });
  assert.ok(!stdout.includes(secretPath) && !stderr.includes(secretPath));
}

// Outcome classes select colours; the default route reads HOMEBOY_WEBHOOK_URL.
{
  const hook = await server();
  const args = [...reportArgs];
  args[3] = 'failed';
  const { code } = await run([...args, '--route', 'default'], { HOMEBOY_WEBHOOK_URL: hook.url });
  hook.instance.close();
  assert.equal(code, 0);
  assert.equal(hook.requests[0].body.embeds[0].color, 15158332);
  assert.equal(hook.requests[0].body.embeds[0].url, undefined);
}

// Descriptions are capped to the embed limit.
{
  const hook = await server();
  const args = [...reportArgs];
  args[7] = 'x'.repeat(5000);
  const { result } = await run([...args, '--route', 'default'], { HOMEBOY_WEBHOOK_URL: hook.url });
  hook.instance.close();
  assert.equal(result.delivery.truncated, true);
  assert.equal([...hook.requests[0].body.embeds[0].description].length, 4096);
}

// A missing URL is a terminal not_configured rejection; a dry run only checks the route.
{
  const missing = await run([...reportArgs, '--route', 'deploys']);
  assert.equal(missing.code, 1);
  assert.equal(missing.result.terminal_rejection.reason_code, 'not_configured');
  assert.equal(missing.result.terminal_rejection.validation_field, 'HOMEBOY_WEBHOOK_URL_DEPLOYS');

  const dry = await run([...reportArgs, '--route', 'deploys', '--dry-run']);
  assert.equal(dry.code, 0);
  assert.equal(dry.result.status, 'dry_run');

  const bad = await run([...reportArgs, '--route', 'https://evil.example/x', '--dry-run']);
  assert.equal(bad.code, 1);
  assert.equal(bad.result.terminal_rejection.reason_code, 'invalid_route');
}

// HTTP failures are reported, not swallowed.
{
  const hook = await server(401);
  const { code, result } = await run([...reportArgs, '--route', 'default'], { HOMEBOY_WEBHOOK_URL: hook.url });
  hook.instance.close();
  assert.equal(code, 1);
  assert.equal(result.error.kind, 'auth_error');
}

console.log('webhook notify tests passed');
