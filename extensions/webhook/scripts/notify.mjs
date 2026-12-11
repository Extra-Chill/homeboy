#!/usr/bin/env node

// Generic JSON webhook notification transport.
//
// Posts one embed per event: {"embeds":[{"title","description","color","url"}]},
// the shape Discord-compatible webhooks accept. The route names which webhook
// to use; the webhook URL itself is a secret read from the environment and is
// never echoed:
//
//   --route default  -> HOMEBOY_WEBHOOK_URL
//   --route <name>   -> HOMEBOY_WEBHOOK_URL_<NAME> (upper-cased, '-' -> '_')
//
// `--status` selects the embed colour. Deploy report outcome classes
// (`homeboy deploy report`) and run statuses both map; anything else is grey.

import fs from 'node:fs';
import { fileURLToPath } from 'node:url';

const RESULT_SCHEMA = 'homeboy/webhook-notification-result/v1';
const TITLE_LIMIT = 256;
const DESCRIPTION_LIMIT = 4096;
const ROUTE_PATTERN = /^[a-z0-9][a-z0-9_-]{0,63}$/;

const GREEN = 3066993;
const RED = 15158332;
const ORANGE = 15105570;
const AMBER = 16098851;
const PURPLE = 10181046;
const GREY = 9807270;

export const STATUS_COLOURS = {
  deployed: GREEN,
  pass: GREEN,
  completed: GREEN,
  dry_run: PURPLE,
  failed: RED,
  fail: RED,
  error: RED,
  setup_failed: RED,
  misconfigured: ORANGE,
  workflow_failed: AMBER,
  nothing_deployed: AMBER,
};

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const validation = validate(args, process.env);
  if (!validation.ok) return finish(rejection(validation));

  const embed = renderEmbed(args, process.env);
  const proof = {
    route: validation.route,
    description_length: embed.description.length,
    truncated: embed.truncated,
  };
  if (args.dryRun) {
    return finish({ schema: RESULT_SCHEMA, status: 'dry_run', delivery: proof, attempts: 0 });
  }

  let response;
  try {
    response = await fetch(validation.url, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ embeds: [embed.embed] }),
    });
  } catch {
    return finish(failure('delivery_error', 'Webhook request could not be completed.', proof));
  }
  if (response.ok) {
    return finish({ schema: RESULT_SCHEMA, status: 'delivered', delivery: proof, attempts: 1 });
  }
  const kind = response.status === 401 || response.status === 403
    ? 'auth_error'
    : response.status >= 400 && response.status < 500 && response.status !== 429
      ? 'input_error'
      : 'delivery_error';
  return finish(failure(kind, `Webhook returned status ${response.status}.`, proof, response.status));
}

function parseArgs(tokens) {
  const args = { dryRun: false };
  const names = new Set(['run-id', 'status', 'title', 'body', 'route', 'transport']);
  for (let index = 0; index < tokens.length; index += 1) {
    const token = tokens[index];
    if (token === '--dry-run') {
      args.dryRun = true;
      continue;
    }
    const flag = token.startsWith('--') ? token.slice(2) : '';
    if (!names.has(flag) || index + 1 >= tokens.length) {
      args.error = 'Expected --run-id, --status, --title, and --body; --transport, --route and --dry-run are optional.';
      return args;
    }
    args[flag.replace(/-([a-z])/g, (_, letter) => letter.toUpperCase())] = tokens[index + 1];
    index += 1;
  }
  return args;
}

function validate(args, env) {
  if (args.error || ![args.runId, args.status, args.title, args.body].every(nonEmpty)) {
    return invalid('invalid_request', undefined, args.error || 'run-id, status, title, and body must be non-empty.');
  }
  const route = nonEmpty(args.route) ? args.route.trim() : 'default';
  if (!ROUTE_PATTERN.test(route)) {
    return invalid('invalid_route', 'route', 'route must be `default` or a webhook name of lowercase letters, digits, `_` or `-`.');
  }
  const variable = route === 'default'
    ? 'HOMEBOY_WEBHOOK_URL'
    : `HOMEBOY_WEBHOOK_URL_${route.toUpperCase().replace(/-/g, '_')}`;
  const configured = env[variable]?.trim();
  if (!configured) {
    // A dry run validates the route's form; the URL belongs to whichever
    // process later delivers.
    if (args.dryRun) return { ok: true, route };
    return invalid('not_configured', variable, `Set ${variable} to the webhook URL for route \`${route}\`.`);
  }
  let url;
  try {
    url = new URL(configured);
  } catch {
    return invalid('invalid_configuration', variable, `${variable} must be a valid HTTP(S) URL.`);
  }
  if (url.protocol !== 'https:' && url.protocol !== 'http:') {
    return invalid('invalid_configuration', variable, `${variable} must be an HTTP(S) URL.`);
  }
  return { ok: true, route, url };
}

export function renderEmbed(args, env = process.env) {
  const link = payloadPrimaryLink(env);
  const description = truncate(args.body, DESCRIPTION_LIMIT);
  const embed = {
    title: truncate(args.title, TITLE_LIMIT).text,
    description: description.text,
    color: STATUS_COLOURS[args.status] ?? GREY,
    ...(link ? { url: link } : {}),
  };
  return { embed, description: description.text, truncated: description.truncated };
}

function payloadPrimaryLink(env) {
  if (env.HOMEBOY_NOTIFY_PAYLOAD_SCHEMA !== 'homeboy/notification-payload/v1') return undefined;
  try {
    const payload = JSON.parse(env.HOMEBOY_NOTIFY_PAYLOAD);
    const links = Array.isArray(payload?.links) ? payload.links : [];
    const primary = links.find((entry) => entry?.primary && typeof entry.url === 'string');
    return primary && /^https?:\/\/\S+$/.test(primary.url) ? primary.url : undefined;
  } catch {
    return undefined;
  }
}

function truncate(text, limit) {
  const characters = [...String(text)];
  if (characters.length <= limit) return { text: String(text), truncated: false };
  return { text: `${characters.slice(0, limit - 1).join('')}…`, truncated: true };
}

function nonEmpty(input) {
  return typeof input === 'string' && input.trim() !== '';
}

function invalid(reasonCode, field, error) {
  return { ok: false, reasonCode, field, error };
}

function rejection(validation) {
  return {
    schema: 'homeboy/notification-transport-result/v1',
    status: 'rejected',
    attempts: 0,
    terminal_rejection: {
      schema: 'homeboy/notification-transport-rejection/v1',
      reason_code: validation.reasonCode,
      ...(validation.field === undefined ? {} : { validation_field: validation.field }),
    },
    error: { kind: 'input_error', message: validation.error },
  };
}

function failure(kind, message, delivery, httpStatus = undefined) {
  return {
    schema: RESULT_SCHEMA,
    status: 'failed',
    error: { kind, message, ...(httpStatus === undefined ? {} : { http_status: httpStatus }) },
    delivery,
    attempts: 1,
  };
}

function finish(result) {
  process.stdout.write(`${JSON.stringify(result)}\n`);
  process.exitCode = result.status === 'failed' || result.status === 'rejected' ? 1 : 0;
}

// Run only when executed, not when imported; compare resolved paths so a
// linked install still runs.
if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) await main();
