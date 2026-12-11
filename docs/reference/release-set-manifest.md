# Release Set Manifest

A release set is a caller-supplied, product-agnostic source-membership contract. It is versioned by `schema` and has a deterministic SHA-256 identity after components are sorted by ID.

```json
{
  "schema": "homeboy/release-set/v1",
  "components": [
    { "id": "component-a", "ref": "0123456789012345678901234567890123456789" },
    { "id": "component-b", "ref": "0123456789012345678901234567890123456789", "required": false }
  ]
}
```

`id` and `ref` are required. `required` defaults to `true`. IDs must be unique. Missing required components fail preflight; unavailable optional components are omitted from deployment. Consumers can compare the normalized set with observations and receive deterministic `missing`, `unexpected`, and `mismatched` lists.

`homeboy deploy --project <project> --release-set <path> --dry-run` performs registry lookup, clean-Git-checkout validation, and exact-ref inspection for every available component before deployment mutates a remote target. Ref inspection evaluates every member and reports failures in component-ID order, so one invalid ref cannot hide another preflight failure. Each available component is materialized and deployed from its own manifest ref; dry-run output includes the normalized release-set identity plus every component's requested ref and resolved SHA. `--ref` is excluded because the manifest owns those source identities.

## Release-asset pins

An entry may pin a published release asset instead of a source ref:

```json
{ "id": "component-c", "ref": "v1.2.3", "version": "1.2.3",
  "artifact": { "name": "component-c.zip", "sha256": "<hex digest>" } }
```

`ref` is the release tag, `version` the version the asset embeds, and `artifact` the exact published bytes. Pinned entries need no source checkout. Deploy downloads the tag's asset and refuses before any remote write — including under `--dry-run` — when the tag, asset name, or SHA-256 no longer match. "Latest" is never re-resolved for a pinned component.

`homeboy deploy <project> --outdated --dry-run --emit-release-set <path>` writes the plan's selection as such a manifest (and includes it under `release_set` in the JSON result). Every planned component must deploy a release asset; a plan with nothing outdated emits an empty set. `homeboy deploy <project> --release-set <path> --confirm-dangerous` then deploys exactly that set, so a gate run against the plan covers what ships. An empty set (`"components": []`) is a clean no-op.

Release-set deploy currently accepts one `--project` target at a time. A failure before deployment leaves source checkouts and remote targets unchanged. After deployment starts, Homeboy retains its existing per-component failure reporting; transfer failures are not a transactional rollback protocol. Multi-project/fleet/shared release sets, runtime comparison, and rollback orchestration remain follow-up work.
