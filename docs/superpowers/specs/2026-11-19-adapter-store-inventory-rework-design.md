# Adapter store inventory rework (#1139)

## Current review corrections

The current base is `feat/1580-runtime-env-guard` (#1637); #1635's prepared
Axum startup is already in the branch history. The merge and retarget steps
below describe that earlier rework, not new integration instructions.

Spin's synchronous config and secret reads use the component-aware executor
from the pinned Spin SDK. The generic executor can stop driving a suspended
WASI import. A retained `store-runtime` example wraps the real `default`
config store with a 100 ms WASI sleep: direct await completes, the old bridge
times out, and the corrected bridge returns the distinguishable stored value.
Actual component variables, startup, discovery, signature verification and
signed outbound auctions are exercised separately. The test does not claim
that the variable host call itself was forced to suspend.

Cloudflare provisioning uses the unified manifest, not the reference
`cloudflare.toml`. Operators select `TRUSTED_SERVER_RUNTIME_KV` with
`EDGEZERO__STORES__KV__TRUSTED_SERVER_RUNTIME_KV__NAME`. The guide and an actual
CLI dry-run test cover the selector while leaving app-config staging separate.
No adapter default, namespace collision rule or deployed resource is changed.

Both worker adapters retain separate `store-runtime` examples and
`scripts/test-runtime-stores.mjs`. Their handlers obtain generic KV through
the production `build_runtime_services` with genuine EdgeZero request
contexts. Separate HTTP requests write, read and delete a sentinel; config
metadata stays separate. Missing bindings preserve the typed errors,
readiness and ordinary publisher routes. Spin's missing private key prevents
provider dispatch; Node independently verifies a real signed auction when
the key is present. Cloudflare's unsupported signing behavior stays intact.
Fixture routes exist only in the examples, never the production entry points.

The existing worker-runtime CI matrix builds, lints and runs these fixtures.
Local runtime results and hosted CI are separate evidence. Current repository
gates apply before publication; the earlier plan's targeted-only validation
instruction is historical. Deployed storage behavior is not qualified by the
local runtimes.

## Contract

Keep `trusted_server_kv`: identity records need an EdgeZero-declared store.
Wire generic KV on Fastly, Cloudflare and Spin as in #1627; deliberately leave
Axum unsupported (`KvError::Unavailable`) until #1587 supplies the shared
EdgeZero record backend and #1574 enables it on Axum. Do not introduce a new
Axum provider or change EdgeZero. Missing optional KV must not prevent pages
from being served.

## Rework

- Merge `feat/1573-axum-production-serving` (#1635), never rebase; retain its
  prepared-store startup from #1531. Retarget #1627 to that branch. It is the
  appropriate base because it supplies the production Axum startup contract.
- Remove the Axum file KV environment variable, file database wrapper,
  initialization, file-specific dependency and tests. Keep the base's
  unavailable store, with a context-path regression asserting unavailable
  reads and writes. Prepared config and secrets remain immutable snapshots
  loaded once before listening, with no legacy environment fallback.
- Preserve Fastly context-registry KV, Cloudflare's named binding, Spin's
  declared KV and request-time config from `default`, including signing.
  Preserve the existing shared handle bridge and dead fixture cleanup.
- Reconcile every current inventory/guide/README claim and the original design
  and plan with the new Axum contract. Explain that generic KV is infrastructure;
  identity record migration is separate work. Record the maintainer decision in
  the PR. Keep unsupported request-signing responses accurate.

## Acceptance and preservation

| Boundary               | Required evidence                                                                                                                                                                                       |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Axum request context   | Prepared snapshots used; generic KV reads/writes return `Unavailable`                                                                                                                                   |
| Axum production binary | Prepared-store startup and publisher page succeed; runtime KV reported unavailable                                                                                                                      |
| Fastly real binding    | Declared store opens and write/read crosses handles; absent binding gives `OpenFailed` while publisher pages succeed                                                                                    |
| Spin config/signing    | Real `spin up` reads distinguishable signing metadata from `default`; captured auction KID matches default metadata and signature verifies against its public key; matching private-key absence control |
| Cloudflare binding     | Existing named-binding and unsupported signing tests still pass                                                                                                                                         |
| Stack                  | Merged Axum builds; #1637 guard executed in a disposable merge with its complete prerequisites; sibling changes not shipped                                                                             |
| Delivery               | Existing PR updated, signed commits pushed, complete diff reconciled; local repository gates pass and hosted checks are confirmed separately on the correction revision                                 |

Use disposable synthetic configuration and controlled origins. Do not edit
`trusted-server.toml` or `.env`; preserve local setup, back up and restore any
necessary temporary changes. Retained example-only routes establish generic KV
infrastructure through real request services because no production generic KV
consumer exists yet. They must not be added to production entry points or
described as identity storage proof.
Stop owned servers and remove owned scratch resources when complete.

## Alternatives

Renaming the file-store variable would satisfy a naming rule but still violate
the declared-store architecture. Implementing a new Axum store duplicates
#1587/#1574. Removing `trusted_server_kv` defeats the chosen identity direction.
Retaining the base's unavailable Axum store is the smallest compatible change.

## Review log

- Round 1: clarified guard prerequisites and disposable merge evidence, fresh-process
  regression isolation, retained startup dependencies, Worker runtime coverage,
  full-tree documentation reconciliation, and cryptographic signing controls.
- Round 2: independent reviews confirmed all blocking and optional findings
  addressed; no unresolved findings before implementation.

## Store ID split (2026-11-25)

The generic runtime KV store's logical ID is `trusted_server_runtime_kv`
(Cloudflare binding `TRUSTED_SERVER_RUNTIME_KV`). `trusted_server_kv` is kept
for the identity record store that #1574 declares, so generic KV writes can
never land in identity records. "Keep `trusted_server_kv`" above refers to that
identity store.

## Runtime KV removed (2026-12-03)

The maintainer removed the generic runtime KV store `trusted_server_runtime_kv`
because nothing reads or writes it and each Fastly KV store costs money. Its
declaration, adapter wiring, `KvHandleStore`, fixtures and documentation are
gone. `RuntimeServices::kv_store()` stays unavailable on every adapter until a
consumer, such as the robots.txt cache (#1355, #1365), needs it.
`trusted_server_kv` stays declared as before.
