# Cloudflare Workers Extension

`cloudflare-workers` deploys a Cloudflare Worker from an immutable contract file. It verifies the clean checkout and Wrangler target, applies declared secrets through stdin, deploys, runs HTTP gates, and rolls back to the deployment recorded before the attempt when secret provisioning, deployment, or a gate fails.

The extension no longer registers `cloudflare-workers.deploy` for `homeboy deploy`. If your component and project selected that provider, move their policy and target settings into a Worker contract, remove the old provider selection and project input, and run the extension directly.

## Contract

Start from [`examples/deploy-contract.json`](examples/deploy-contract.json):

```sh
homeboy extension run cloudflare-workers -- --contract deploy-contract.json
```

To validate without deploying:

```sh
homeboy extension run cloudflare-workers -- --dry-run --contract deploy-contract.json
```

Dry-run validates the immutable revision and clean worktree, Wrangler config/account/bindings, authentication, Wrangler's own dry-run, declared secret descriptor availability, and gate declarations. For contracts with Worker secrets it also inspects the target's active deployment and latest version to report the planned ordering. It emits the normal structured result with `mode: "dry_run"` and `status: "validated"`; it does not run predeploy commands or HTTP gates, read secret values, write a result file, provision secrets, deploy, or roll back.

The contract requires a clean worktree, exact Git revision, Wrangler config, Worker and account identifiers, expected binding names, secret descriptors, and HTTP gates. A repository-owned contract can set `repository.worktree` to `.` to resolve the Git root containing the contract and `repository.revision` to `HEAD` to resolve the checked-out full commit SHA before preflight. Result evidence always records that concrete SHA. Literal worktree paths and immutable SHAs remain available for externally generated contracts. Optional `predeploy_commands` run after immutable-source and provider preflight but before secret writes or Worker deployment. Each command declares a safe ID, direct executable, bounded string argument array, optional repository-contained working directory, and optional timeout. Shell executables and working-directory traversal are rejected. A command may reference one separately declared `secret_inputs` ID through `stdin_secret_input`; up to 64 KiB of exact private bytes are delivered only on stdin. Input environment variables are removed from every child environment, input files and resolved symlinks remain repository-contained, and secret inputs are never provisioned as Worker bindings. Evidence records only command IDs, status, and elapsed time; stdout, stderr, arguments, paths, input descriptors, and values are omitted. A pre-deploy failure or any resulting source drift stops before Worker mutation.

A secret has exactly one descriptor: an environment variable name or a file path. Values are read only when applying the contract and sent directly to `wrangler secret put` through stdin, without staging a copy on disk. They are never command arguments or evidence fields, and secret-write output is omitted.

If the latest Worker version is active, secrets are provisioned before deployment as usual. If a rollback or an undeployed upload leaves a newer version inactive, Homeboy deploys the contract's immutable revision first, then attaches secrets to that deployment. This briefly serves the new revision before the declared secrets are attached. HTTP gates run only after secret attachment, and a deployment, attachment, or gate failure rolls back to the version active before the attempt, not the inactive latest version. Preflight evidence records the selected `secret_plan` and compared identities; the deploy-first path also records the deployment before secret writes and the final deployment after those writes.

The result is `homeboy/cloudflare-worker-deploy-result/v1`. It records source revision, redacted deterministic stage progress, prior and deployed Worker deployment/version IDs, rollback status, and remediation. Raw Wrangler output and gate bodies are omitted.

Existing targets remain the default. Set `target.create_if_missing` to `true` to explicitly create a new Worker from the immutable source. Homeboy records the bootstrap deployment, provisions secrets only after the target exists, then performs the normal gated deployment. Missing targets without this declaration fail closed.

Gates run once by default. To opt into bounded readiness retries, declare all retry fields on that gate:

```json
{
  "id": "health",
  "url": "https://example.com/health",
  "expected_status": 200,
  "retry": {
    "attempts": 3,
    "retry_delay_ms": 1000,
    "transient_statuses": [500, 502, 503, 504]
  }
}
```

The retry budget includes the first request. Listed unexpected HTTP statuses, timeouts, and network errors use the remaining budget. Text, response-body-limit, and all other status mismatches fail immediately and retain rollback behavior. Gate evidence records each attempt's ordinal, status (HTTP status, `timeout`, or `network_error`), and elapsed milliseconds; it omits response bodies, URLs, headers, and secrets.

Set `durability.redeploy_same_revision` to redeploy the same checked-out revision after the first successful gate sequence and run the same gates again. Secrets are provisioned once as part of the first deployment by default; set `durability.rotate_secrets: true` only when the durability proof explicitly requires a second secret write. This proves the declared external behavior survives a runtime replacement; it does not prove durability of state that the declared gates do not exercise.

## Limits

The contract targets Wrangler 4.112's `deployments list --json` and `versions list --json` responses and `rollback <version-id>` command. A weighted multi-version deployment is rejected because no version selection policy is in this initial contract. It intentionally does not infer bindings, routes, secret names, or gates from application code. Declare those externally so the same extension can deploy any Worker.
