# Webhook Notifications

Delivers Homeboy notifications to a generic JSON webhook as one embed:

```json
{ "embeds": [{ "title": "...", "description": "...", "color": 3066993, "url": "<run link>" }] }
```

The shape is accepted by Discord-compatible webhooks. The transport id is
`webhook.embed`.

## Routes and secrets

The route is a non-secret webhook name. The URL is a secret read from the
environment and never echoed:

| Route | Environment variable |
|-------|----------------------|
| `default` | `HOMEBOY_WEBHOOK_URL` |
| `<name>` | `HOMEBOY_WEBHOOK_URL_<NAME>` (upper-cased, `-` becomes `_`) |

## Deploy reports

`homeboy deploy report` sends the outcome class as `--status`. The transport
uses it to pick the embed colour: `deployed` is green, `dry_run` purple,
`failed`/`setup_failed` red, `misconfigured` orange, and
`workflow_failed`/`nothing_deployed` amber. Any other status is grey. The
payload's primary link (`--run-url`) becomes the embed `url`.

```sh
HOMEBOY_WEBHOOK_URL_DEPLOYS="$WEBHOOK" homeboy deploy report \
  --from external/operations-*.json monorepo/operations-*.json \
  --subject example.com --run-url "$RUN_URL" \
  --notification-transport webhook.embed --notification-route deploys
```
