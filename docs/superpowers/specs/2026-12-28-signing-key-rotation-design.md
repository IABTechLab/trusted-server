# Rotate request-signing keys across adapters

[Issue #1871](https://github.com/IABTechLab/trusted-server/issues/1871) requires an overlap period and deliberate retirement across four runtimes.

## Decision

Keep Fastly's authenticated management API and `ts keys ... --service`. Use operator publication and reload on Axum, Cloudflare and Spin. Their admin writes remain unsupported. Putting management credentials in every instance would expand privileges and require coordinated writes across separate stores. EdgeZero tracks [managed rotation](https://github.com/IABTechLab/edgezero/issues/140) and [operator secret writes](https://github.com/IABTechLab/edgezero/issues/284).

Use `ts keys rotate --keyring PATH --init` once, then rotate or deactivate without initialization. The operator owns one private regular file per deployment in a protected directory. Serialize writers with an adjacent lock, reject insecure permissions on Unix and atomically replace the file. Keep the existing confirmation for permanent deletion. An optional `--publish-with PROGRAM` runs the operator's executable directly with the updated secret on stdin and suppressed output. Otherwise the file is staged for explicit secret import. Report publication failure separately after saving so the operator can republish identical bytes. Never imply reload or propagation. Serialize deployments externally, including retries. Keep backups protected and avoid rolling back retirements.

## Data and activation

One bounded versioned JSON secret contains a current ID and a list of unique IDs, active flags and base64 Ed25519 seeds. Derive public JWKs with the existing library. Reject malformed state, reserved metadata IDs, invalid new IDs, duplicates, inactive current keys and attempts to retire the current key. Retired entries stay private until deletion. The serving path exposes only active public keys and uses the current seed to sign. Require active membership even when a retained Fastly or legacy Spin JWK is still readable.

Axum loads `request_signing_keys` from its prepared default secret provider within startup limits when signing is enabled. Cloudflare uses a Worker secret and Spin a declared secret variable. Use explicit selection on Spin to preserve legacy KV and per-key variables without reverting to stale keys on secret failure. Retain existing settings validation and Fastly store IDs. Reject invalid selected inputs before readiness. Keep generic stores unchanged. No changes to consent, identity or signed payload fields. Never log or publish private material in discovery.

Roll out compatible readers before enabling the new path. Restart or redeploy after publication. Verify all instances and downstream caches have refreshed before retiring a key. Local rotation alone cannot coordinate a rolling fleet.

Set `request_signing.keyring = true` (default false) with `enabled = true` and logical IDs `jwks_store` and `signing_keys`. Reject selection on Fastly or when disabled. Without selection preserve prior behavior, including Axum refusing enabled signing. The v1 secret is at most 4096 bytes, with fields `version`, `current`, and `keys` (array of objects with `kid`, `active`, `seed`). Use standard padded base64 for each 32-byte seed. The limit includes retired entries.

The guide will show stdin publishers for the Worker binding `request_signing_keys` via Wrangler, and private service environment files for Axum (`EDGEZERO__SECRETS__REQUEST_SIGNING_KEYS`) and Spin (`SPIN_VARIABLE_V_TRUSTED_X5FSERVER_X5FSECRETS_V_REQUEST_X5FSIGNING_X5FKEYS`). Retry the same publisher with the saved file redirected to stdin. Restart local processes with the new environment or confirm Worker rollout. Use a coordinated cutover with signing traffic paused until discovery caches refresh. Mixed generations cannot guarantee verification of a newly issued signature. Existing Spin users can stay on legacy storage or populate the v1 file from existing active seeds and current ID in a protected directory, compare the public set before switching and test a prior signature. Do not initialize over an existing deployment.

Fastly must distinguish a confirmed missing config entry from a failed lookup. Initialize only when both current and active metadata are absent. Before any rotation or retirement write, refuse errors, partially missing state and a current ID outside the active set. Reject reserved IDs and fail closed on errors checking a proposed ID. Serialize management operations and wait for propagation between writes. Test that a transient metadata failure leaves the old signature verifiable and causes no writes.

If the first Fastly current-ID write fails after public activation, wait for propagation and inspect both stores under exclusive operator control. Confirm there is no current ID, exactly one intended active ID, a matching public JWK and an available private entry from the same operation. Restore only `current-kid` through Fastly management, then check a signed request against discovery. Stop for manual reconciliation on ambiguity. Do not regenerate the key. Test that the partial state refuses writes, explicit repair preserves the first key and subsequent rotation keeps it active.

Treat failed Fastly active-list publication as indeterminate. Keep both new entries and stop before changing the current ID. After propagation, reconcile the list under exclusive control. If the list includes the new ID, keep its entries and verify discovery before completing activation. Otherwise clean up only confirmed unreferenced entries. Test an applied write with a lost response and confirm A still signs, appears in discovery and verifies.

## Verification

Exercise the CLI, failed and concurrent writes, invalid secrets, current-key protection and deletion. On each adapter check discovery of A then A+B, verification of the original signature during overlap, rejection after soft retirement, continued B verification and tampered payload rejection. Check actual outbound use of B, public-only discovery, legacy Spin and disabled configurations. Distinguish scripted Fastly management from live deployment.

## Review log

- Round 1 found gaps in provider publication, retry, selection and migration. Specified bindings, schema, staged recovery and coordinated cutover.
- Round 2 identified a collision with ordinary application secret references. Reserve the binding case-insensitively in the shared reference walker before fetching any corresponding value, even with signing disabled. Test both collection and resolution. Operators using that name for another purpose must rename it first.
- Round 3 identified a potential loss of overlap on Fastly lookup failure. Added explicit absence, consistency and no-write controls.
- Round 4 found a partial first-rotation recovery gap. Added a narrowly scoped repair procedure and a follow-up rotation control.
- Round 5 identified ambiguous write outcomes. Keep the new pair after failed active-list publication to prevent dangling public references.
- Round 6 found no remaining blockers. Preserve the retained-public-key regression in every applicable verification path.
