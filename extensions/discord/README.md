# Discord Notifications Extension

`discord` is an outbound-only Homeboy notification transport. It posts a run-completion message through Discord's REST API but does not own inbound interactions, buttons, or an orchestration lifecycle. Homeboy's durable run/daemon lifecycle remains authoritative.

Requires a Homeboy version with typed notification transport registry support.

## Setup

Install the extension and select exactly one authentication mode. Keep credentials in your shell secret manager or service environment; the helper never writes them or includes them in its JSON result.

```sh
homeboy extension install https://github.com/Extra-Chill/homeboy-extensions --id discord

# Bot REST delivery. This optional channel is used only for route-less operations
# notifications; a run-scoped route always takes precedence.
export DISCORD_BOT_TOKEN='...'
export DISCORD_OPERATIONS_CHANNEL_ID='123456789012345678'

# Or webhook delivery to its configured default channel.
export DISCORD_WEBHOOK_URL='https://discord.com/api/webhooks/...'
```

Homeboy discovers the `discord.run-completion` transport from this extension's
manifest. Select it explicitly or configure it as `notifications.default_transport`.
For delivery as an agent turn rather than a REST post, see Homeboy's
[built-in session notifications](../../docs/reference/configuration.md#session-notifications).

## Usage

`KIMAKI_BOT_TOKEN` is a deprecated fallback for `DISCORD_BOT_TOKEN` and is
reported in `deprecations` when used.

### Explicit routes

The canonical thread form is `discord:v1:thread:<thread-id>`; it and legacy
guild-bearing routes remain accepted for existing persisted runs. These routes
post through the configured Discord bot or webhook; they do not start a turn.

```sh
homeboy --notification-transport discord.run-completion \
  --notification-route 'discord:v1:thread:234567890123456789' \
  --detach-after-handoff test
```

Start the daemon after setting its service environment or shell:

```sh
homeboy daemon ensure-running
```

The helper emits one typed JSON envelope to stdout, for example:

```json
{"schema":"homeboy/discord-notification-result/v1","status":"delivered","delivery":{"mode":"bot","route_kind":"thread","destination":"dynamic_thread","content_length":74,"truncated":false},"attempts":1}
```

Use `--dry-run` to validate arguments and configuration shape without network I/O or secret output:

```sh
node ~/.config/homeboy/extensions/discord/scripts/notify.mjs \
  --run-id run-123 --status pass --title 'homeboy run pass' --body 'Run completed' --dry-run
```

Notifications start with a status marker and bold title. When
`HOMEBOY_NOTIFY_PAYLOAD_SCHEMA` is `homeboy/notification-payload/v1`, the helper
renders `HOMEBOY_NOTIFY_PAYLOAD` JSON as one facts line, individual links, and
individual inline-code action commands. Attachments are ignored. The separate
`Run:` line is omitted when an action command already contains the run ID;
content selection remains Homeboy's responsibility. Without a supported, valid
payload, body line breaks are preserved, whitespace is compacted within each
line, and empty lines are dropped.

Discord content is bounded to 2,000 characters. The helper retries a Discord `429` at most twice, using the service's `retry_after` value capped at five seconds. Authentication and destination/input rejections are reported as typed `auth_error` or `input_error` results; credentials, webhook URLs, and destination IDs are never included in diagnostics.

A request refused before any delivery attempt (missing or ambiguous auth mode, no destination, malformed route, or invalid configuration) is reported as a Homeboy terminal rejection, so the outbox stops instead of retrying an event that cannot succeed:

```json
{"schema":"homeboy/notification-transport-result/v1","status":"rejected","attempts":0,"terminal_rejection":{"schema":"homeboy/notification-transport-rejection/v1","reason_code":"not_configured","validation_field":"auth"},"error":{"kind":"input_error","message":"Configure exactly one auth mode: DISCORD_BOT_TOKEN or DISCORD_WEBHOOK_URL."}}
```

Reason codes are `invalid_request`, `invalid_route`, `not_configured`, and `invalid_configuration`. Result evidence exposes only a route kind and a safe destination classification.

`DISCORD_OPERATIONS_CHANNEL_ID` is an optional bot-mode operations fallback only
when a run has no route. Without a route or this explicit fallback, bot delivery
fails closed. Webhooks use their configured default channel without a route, or
an explicit dynamic thread route; webhook delivery never reads ambient thread
configuration. Bot tokens remain service-level authentication and never appear
in routes.

`DISCORD_API_BASE_URL` is an optional HTTP(S) API base override for deterministic local testing only. Production bot delivery defaults to `https://discord.com/api/v10`.
