# Active task ownership by caller

Coding runtimes can associate work with an opaque caller reference through
`HOMEBOY_CALLER_CONTEXT`. Cook captures it into the existing `client_context`
before dispatch; native submission freezes it in the original controller plan
and durable run. An explicit `client_context.caller_context` takes precedence.
The reference is routing metadata, not a permission grant.

`HOMEBOY_REQUESTER` independently captures an opaque requester in
`client_context.requester` for durable PR attribution. See
[GitHub App publication](github-app-publication.md) for configuration and merge
protection requirements.

Set `HOMEBOY_AGENT` when starting a Cook to name the calling agent in the PR's
AI disclosure. It is optional and accepts a single-line display name of up to
512 bytes. Cook captures it as `client_context.agent` (an explicit value there
takes precedence) and carries it through Lab handoff, detachment, retries, and
finalization without setting it on the daemon. The name is display-only and
grants no authority. If omitted, the disclosure shows the execution runtime
and model without an `Agent` field.

Controller workspace resolution publishes the authoritative repository and
checkout in the plan’s `caller_workspace` request projection and seals it in
the run’s Cook workspace binding. This binding is separate from a runner’s
execution directory and persists across transport.
An original run's caller association cannot be reassigned by a later update.
Follow-up plans inherit that association and controller checkout across retries,
including when the worker reads a separate baseline or scratch checkout.
Queued Lab admissions publish a verified existing destination before execution
capacity becomes available.

An explicit `caller_workspace: null` on the plan declares pending checkout
ownership. Cook admission markers also retain that pending intent. A maintenance job may carry
the caller reference for notifications without claiming checkout ownership; such
unscoped jobs are outside the ownership query’s owner bound.

```sh
homeboy agent-task active-scope --context opaque-caller-reference
```

The response data uses `homeboy/agent-task-active-scope/v1` with:

- `caller_context`: the requested reference;
- `workspaces`: unique `{ repository, working_directory, run_ids }` owners;
- `pending_run_ids`: admitted work without a proved controller checkout.

The read opens the authoritative observation store read-only. The status index
limits lookup to active rows before the query filters by exact caller and
projects the sealed checkout. The query has a fixed 32-owner bound; overflow is
an error. It reads no conversations, task prompts, historical run files or
independent session/task store. Terminal lifecycle updates remove their
ownership from the active result in the same transaction.

Consumers must report multiple checkout owners or pending allocation rather
than choosing a latest row or an unrelated component root. Historical tasks and
ordinary maintenance commands create no active ownership candidates.

After upgrading, old run annotations are not used to reconstruct checkout
ownership. An active Cook without a sealed checkout is reported as pending.
Use `homeboy agent-task recover` for an in-flight Cook that still carries the
retired workspace evidence.
