# Split Integrations into Dedicated Crates and One Ordered Configuration

**Date:** 2026-09-17

**Last revised:** 2026-12-31, against `origin/main` at `b8cf2e5a4`

**Status:** Proposed

**Scope:** Move all concrete Rust and browser integrations, including the
server-side identity providers, into two statically compiled workspace crates,
introduce typed multi-capability registration, and make ordered
`[integrations]` configuration the single inventory for concrete integrations,
their auction providers, and their identity providers.

## Summary

Trusted Server will separate concrete integrations from its neutral Rust and
browser runtimes.

The workspace gains two crates:

- `trusted-server-integrations`, containing all concrete Rust integrations and
  all concrete server-side identity providers.
- `trusted-server-integrations-js`, containing all integration-specific
  TypeScript, JavaScript assets, fixtures, tests, and generated bundles.

It also loses one. `trusted-server-identity-providers`, which landed after this
design was first drafted, holds vendor code that implements core contracts,
exactly like the integrations. Its eight vendors become ordinary integrations in
`trusted-server-integrations`, its generated `pull-sync` provider moves with
them, and the separate crate is deleted. Milestone 1 does not change how
operators configure them. Milestone 2 moves `[[ec.identity_providers]]` under
`[integrations.<id>]` together with the auction providers.

`trusted-server-core` will retain neutral integration and identity contracts
and execution engines. `trusted-server-js` will retain the neutral browser
runtime. The adapters and CLI will use `trusted-server-integrations` as the
statically linked application composition root.

Each Rust integration will expose one definition that may register multiple
typed capabilities. APS, for example, may register proxy, head-injection,
JavaScript, and OpenRTB-profile capabilities. Capabilities are subsystem-owned
types and traits, not a single `IntegrationType` enum and not a discriminator
in operator configuration.

`[integrations]` will become the only operator inventory for concrete
integrations. An integration will own all of its settings, including any named
auction provider instances and any identity provider entries. Global `[auction]`
settings will continue to own cross-integration orchestration such as the
auction timeout, bidder routing, creative policy, and mediator selection.
Global `[ec]` settings will do the same for identity: budgets, partners, the
hashed-email source, and record storage.

Cross-integration runtime order within the same comparable capability phase
will come exclusively from TOML declaration order. Fixed engine seams such as
immediate versus deferred loading, the operator asset policy that runs before
other attribute rewriters, and the diagnostics post-unified position are
named phases, not hidden integration priorities. The config push and
config-store representation will preserve order explicitly; filesystem
discovery order will never affect execution. For auction providers, that order
is also operational priority: it controls request build and response order,
mediator input order, and local equal-price tie-breaking.

Repository discovery started from `origin/main` at `a4e01eb55`. That historical
discovery commit contains the known P1 output defects listed as prerequisites
here and is not an acceptable compatibility golden. The 2026-12-31 review checkpoint is
`b8cf2e5a4`, one commit after the 2.0.0 release. It replaces the 2026-12-28
checkpoint `1b263de46`. Every prerequisite fix listed below has now landed on
`main`, and the checkpoint also includes the 1.0.0 identity work, the request
trace console, the shared health and startup contract, the Prebid bundle rehost
from PR #1744, and the EdgeZero v1.1.0 pin recorded below. It is a
review checkpoint, not the final implementation baseline. Development starts
from a recorded `origin/main` commit at or after it. If a rebase or audit finds
a prerequisite regressed or incomplete, the fix is stacked as a separate,
independently verified commit and need not merge first. Before extraction,
record the corrected baseline, any stacked prerequisite commits, and captured
Next.js/GTM/RSC, browser-runtime, and identity output goldens. This design
changes only the configuration, activation, and ordering behavior called out
explicitly in this document; all other corrected-baseline runtime, browser,
CLI, identity, and cache behavior is preserved.

This remains one design, but it has two merge milestones. The crate and runtime
boundary moves first without changing operator configuration. The ordered,
integration-owned configuration cuts over only after the compatibility-focused
boundary, including its explicitly listed baseline bug fixes, has merged. The
milestones share one target architecture without forcing the packaging move and
configuration migration into one deployment.

The second milestone ships in one major release, called **3.0.0** in this document.
Its runtime reads the old and the new stored configuration, and its `ts` writes
only the new one. An operator deploys the 3.0.0 binary first, with the stored
configuration unchanged, and migrates the configuration later. After the first
push in the new format, going back to a 2.x binary needs the old configuration
restored first.

In this document, **2.x** means the releases just before this one. Like every
earlier release, they read and write only the old stored configuration. The
upgrade starts from 2.x, so an operator on an older release upgrades to 2.x
first. Where the text is about which binaries a store may be linked to, it says
"older than 3.0.0", because the same limit holds for 1.x.

## Context

At the review checkpoint, as at discovery, neutral registry machinery and
concrete integrations share `crates/trusted-server-core/src/integrations`. The
concrete Rust units are:

- `adserver_mock`
- `aps`
- `datadome`
- `didomi`
- `google_tag_manager`
- `gpt`
- `gpt_diagnostics`
- `js_asset_proxy`
- `lockr`
- `nextjs`
- `osano`
- `permutive`
- `prebid`
- `sourcepoint`
- `testlight`

The ordinary builder table registers twelve units. APS and Prebid are also
constructed from the compiled auction plan, and `adserver_mock` supplies the
current mediator. `sdk_url` in the same directory is a shared URL-ownership
helper, not an integration. Core additionally imports concrete integration code
from these places:

- the OpenRTB profile, provider, and routing paths (APS, Prebid,
  `adserver_mock`, and the Prebid consent-cookie rule);
- the auction context and the OpenRTB builder, which name Permutive's per-bidder
  context key and admit Permutive's own field paths (PR #1783);
- settings and the EC engine (Prebid's SharedID storage and consent-hash
  format, and DataDome's test-bypass header name);
- the HTML processor (DataDome tag suppression, GPT diagnostics, and
  Sourcepoint's consent-sync marker);
- the request trace console (GPT diagnostics configuration, decision, and
  cookie action);
- the publisher path, config validation, and config-payload loading.

All four adapters also call GPT diagnostics preparation directly, and Axum
startup reads DataDome configuration to reject a protection source that native
snapshots cannot serve.

Server-side identity providers are a second group of concrete vendor code. They
live in `crates/trusted-server-identity-providers`, added by PR #1608, as nine
kinds: `connectid`, `criteo`, `id5`, `liveintent`, `liveramp`, `pull-sync`,
`sharedid`, `uid2`, and `unifiedid`. Each kind only builds a lookup request and
parses its response through core's `ProviderKind` and `IdentityProvider`
contracts. Core's coordinator performs the HTTP, consent, expiry, and
persistence work. The crate depends only on core. The Fastly and Axum adapters
and the CLI link it. Cloudflare and Spin do not: they reject a configuration
that enables a provider. The vendors' default endpoints, sources, and TCF
vendor IDs live in core's `ec/provider_defaults.rs`, because core applies them
while settings load.

Integration browser code shares a Node project with browser core under
`crates/trusted-server-js/lib/src/integrations`. The build discovers
directories containing `index.ts`, emits an IIFE for each entry point, and
embeds bundles and hashes into the `trusted-server-js` Rust crate. APS renderer
code is imported directly by browser core even though APS does not currently
have its own `index.ts`.

Prebid is the one integration whose browser code Trusted Server embeds but never
serves. Since PR #1744, the publisher builds their own Prebid.js.
`ts prebid client --from-bundle <file>` puts the release's embedded Prebid
installer in front of it and writes one script and a manifest. The publisher
hosts that script and records its URL and hashes in `[integrations.prebid]`. So
a part of each release keeps running from the publisher's host after the server
binary is replaced. This document calls that file the **packaged Prebid
script**. The installer and the server share a protocol number, and on a mismatch
the installer leaves the publisher's own Prebid.js in control. The merged design
is `2026-12-04-prebid-bundle-rehost-design.md`.

The same baseline includes the parser-aware streaming Next.js processor from PR
#1135, managed Prebid User IDs and their OpenRTB EID/EC
flow, LiveRamp configuration through that existing managed-ID facility,
cookie-keyed publisher template caching, additional CLI ad-template and audit
config consumers, and documentation-snippet verification. These are current
behavior and remain in scope for parity even though they landed after this design
was first drafted.

`core/src/ec/prebid_eids.rs` is historically named after the first browser
producer, but its `ts-eids` ingestion, consent checks, EC finalization,
partner-graph ingestion, and admin diagnostics are shared identity machinery.
They remain in core under their current name for this split. Renaming the
neutral module is unrelated cleanup and is deferred. Prebid-owned configuration
and browser-module management move out. The identity coordinator, partner
registry, record handling, and provider contracts also stay in core; only the
vendor implementations and their default values move.

LiveRamp now appears twice, for two different jobs. One is Prebid's managed
`identityLink` User ID module in the browser. The other is the `liveramp`
identity provider kind, which reads an envelope or looks one up on the server.
The two keep separate configuration and separate owners inside the new crate.
The browser module stays Prebid's, under `[integrations.prebid]`. The server-side
provider becomes the `liveramp` integration. The same applies to SharedID.

Configuration is also split by implementation detail. Browser/page settings
use `[integrations.<id>]`, while server auction providers use
`[auction.providers.<instance>]` plus `profile = "aps"` or
`profile = "prebid-server"`. One logical APS integration is therefore
configured in two inventories and may be activated implicitly by an auction
plan. Identity providers add a third inventory, `[[ec.identity_providers]]`,
which names its implementation in a `kind` field. `IntegrationSettings`
currently uses `HashMap`, so integration declaration order is discarded before
registry construction.

These conditions produce six related problems:

1. Core owns both neutral contracts and concrete implementations.
2. Rust registration, auction profiles, deploy validation, and migration guards
   maintain separate concrete inventories.
3. Browser core imports integration-specific code.
4. One logical integration can be configured and activated through unrelated
   locations.
5. Runtime integration order is not a stable property of the operator
   configuration.
6. Vendor code is split between two homes. Page integrations sit inside core
   and identity providers sit in their own crate. Core cannot build an identity
   provider, so the CLI and two adapters each wire that crate in separately, and
   the CLI needs three app-config wrapper types to choose a validation level.

## Related Pull Requests and Disposition (Non-Normative)

The following pull requests explain how some current code arrived in the
repository. They are not design authorities for this specification. The
normative inputs are the decisions in this document and behavior present at the
review checkpoint above.

### PR #1016

PR #1016 introduced the ancestor of the current compiled auction plan. The
following properties are now baseline repository behavior and are preserved
because current consumers depend on them, not because the PR is authoritative:

- Multiple configured instances may use one integration implementation.
- One validated provider identity remains shared by bidder routing, diagnostics,
  and telemetry; this design changes its serialized value from a local ID to a
  qualified ID. Fastly backend names are not built from it: EdgeZero hashes the
  connection settings.
- One validated plan remains authoritative across every adapter and runtime
  consumer.
- The generic OpenRTB transport remains shared.
- Existing routing, timeout, notification, response admission, mediation, and
  telemetry attribution behavior remains unchanged except where provider order
  is observable.

This design changes the configuration location and identity spelling. Provider
instances move below their owning integration, and cross-integration references
use a qualified `<integration>.<instance>` identifier. It also intentionally
changes deterministic provider priority from lexical provider-ID order to
operator declaration order. The pricing algorithm is unchanged, but the first
configured provider wins an equal-price tie. Requests are built in that order
and then leave together in one batch, so a later provider's logical budget is
smaller only by the time spent building the requests before it.

### PR #1135

PR #1135 is part of the review checkpoint. The parser-aware streaming Next.js
implementation and integration-owned fixtures move with their owner. Its
cross-adapter end-to-end case remains in
`trusted-server-integration-tests/tests/parity.rs` and consumes
integration-owned test support; the removed HTML post-processor is not
recreated by this work.

### Baseline Delta, Open Defect, and In-Flight Work Disposition

The following items are tracked at the 2026-12-31 review checkpoint. They are
coordination inputs, not design authorities. "Prerequisite" means the focused
fix must be present and verified in the recorded baseline before extraction
begins. "Landed" means its issue is closed and the fix is on `main` at the
checkpoint. The final baseline gate still checks behavior, not only whether an
issue is closed: if a landed fix has regressed or proves incomplete, its repair
is a separate commit at the base of the implementation stack. The crate split
does not absorb a bug fix into a move commit, and merging the repair first is
not a development gate.

| Item         | Disposition                                                                                                                                                                                                                                                                                                                                                                     |
| ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| #1196        | Prerequisite, landed (PR #1223). Context, log, and DOM-insertion state is shared across IIFEs through transitional `Symbol.for` storage, with a production-artifact test. The milestone-one typed facade supersedes that storage without reverting behavior.                                                                                                                    |
| #1197        | Prerequisite behavior, landed for the context allowlist. The final baseline gate still proves deterministic serialization for every set-valued configuration input before EdgeZero or template hashes depend on it.                                                                                                                                                             |
| #1198        | Prerequisite, landed. Core's `build.rs` emits `TEMPLATE_BUILD_DIGEST` into the template key and `tests/template_build_digest.rs` pins its inputs, including `integrations/gpt.rs` and `gpt_bootstrap.js`. The split reuses that generator for component digests and updates those paths when GPT moves.                                                                         |
| #1199        | Prerequisite, landed (PR #1405). Browser guards and Rust script-source matchers use canonical parsed URL ownership from `integrations/sdk_url.rs`. Both languages read one positive/negative corpus, `lib/test/fixtures/sdk-url-ownership.json`. The helper and corpus move with the integrations.                                                                              |
| #1200        | Prerequisite, landed (PR #1214). The Cargo build writes to a private `OUT_DIR/tsjs-dist`, validates the set, and never reads the shared `dist`. Milestone one gives each browser crate its own such directory. Both crates share the existing `npm ci` file lock.                                                                                                               |
| #1201        | Landed ahead of this design (PR #1455). Deploy validation already rejects unknown integration IDs and fields, even in a disabled block. Runtime warns and ignores an unknown ID, so an older stored blob still starts. Milestone one preserves both halves through the catalog. The schema-1 reader keeps the runtime half, and schema 2 also rejects an unknown ID at runtime. |
| #1202        | Prerequisite, landed (PR #1291) and then overtaken by PR #1744. The Prebid command that read and rewrote operator configuration is gone. `ts prebid client` now packages a Prebid.js file and reads no configuration, so no permission-preserving TOML write is left to carry over. The packaging command keeps its atomic output writes.                                       |
| #1203        | Prerequisite and adopted decision, landed. A parsed non-2xx mediator response is a mediation failure and falls back to local ranking as specified below.                                                                                                                                                                                                                        |
| #1204        | Prerequisite, landed (PR #1257). Every CI job that compiles Rust sets up the pinned Node before its first Cargo step, and `scripts/check-ci-node-pin.mjs` guards that. Jobs added for the new crates follow the same rule.                                                                                                                                                      |
| #1205        | Landed (PR #1501) and adopted. `js_asset_proxy` decides each script URL first and its replacement is terminal. An `enabled` asset that Prebid would remove is rejected. Earlier revisions of this specification rejected that remedy; the rejected-alternatives section records the reversal. Schema 2 keeps it as a named fixed phase.                                         |
| #1206, #1207 | Prerequisites, landed with #1208. Their output regressions are not accepted as differential-harness goldens.                                                                                                                                                                                                                                                                    |
| #1208        | Prerequisite, landed (PR #1222). Script-text rewriters compose, with Next.js/GTM output goldens.                                                                                                                                                                                                                                                                                |
| PR #1745     | Prerequisite, landed. Cookie parsing keeps valid UTF-8 cookies, including non-ASCII values. Lines that are not UTF-8 are dropped with a warning, but by GPT diagnostics' request preparation, so the split moves that drop into core.                                                                                                                                           |
| #791         | Still open, covered by extraction step 4. The current `migration_guards.rs` list does not name every integration file. The Fastly-SDK guard follows the complete moved source set and dependency graph; this design does not add a second migration guard.                                                                                                                      |

The review checkpoint already contains changes that landed after discovery.
They are baseline behavior, not optional input from their former pull requests:

| Item             | Landed baseline contract                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| #879             | Preserve manifest-derived logical config-store defaults, Fastly's one fixed config key (the logical store ID) for every target with the physical store linked per service version, Cloudflare's primary/legacy outer-binding fallback, and the rule that a runtime key override does not change the CLI push destination without an explicit `--key`.                                                                                                                                                                  |
| #900–#903, #1157 | Preserve request-scoped EC snapshots and generation binding, conditional EID writes and conflict follow-up, snapshot-gated pull sync, idempotent withdrawal tombstones, grouped batch-sync ordering/accounting, and removal of the legacy consent-store input. These remain neutral core behavior rather than integration capabilities.                                                                                                                                                                                |
| #1159            | Preserve `Disabled`/`Explicit`/legacy-inferred stored-request intent, post-override usable-impression admission, zero-impression no-transport `Skip` metadata, and response parsing bound to the exact impressions actually sent. The extraction carries the complete existing regression matrix across the prepared-exchange seam.                                                                                                                                                                                    |
| #1169            | Preserve the separate origin-readthrough/shareability gate, method-complete authenticated cache-purge route, and origin diagnostics. Integration requirements may only veto the baseline cache decisions.                                                                                                                                                                                                                                                                                                              |
| #1191            | Preserve first-impression ownership, including pending-render behavior, retained denial tokens, one fallback reservation, and no timer-based release of a Trusted Server claim before render. Its bootstrap and browser test harness move with their owners.                                                                                                                                                                                                                                                           |
| #1209            | Preserve deterministic serialized context allowlists and canonical hashing of config envelopes and template fingerprints.                                                                                                                                                                                                                                                                                                                                                                                              |
| #1107            | Preserve the request trace console (`core/src/trace`, `/_ts/trace*`, and its browser assets). It is a core operator tool, not an integration. GPT diagnostics owns its on/off switch and session cookie today; core receives both as neutral values.                                                                                                                                                                                                                                                                   |
| #1175            | Preserve logical store links and the environment-selected config key in managed deploys. The configuration commands build on the EdgeZero selector it adopted.                                                                                                                                                                                                                                                                                                                                                         |
| #1179            | Preserve reusable Fastly sandboxes and per-document parser budgets. Composition stays immutable, so a reused sandbox may keep it.                                                                                                                                                                                                                                                                                                                                                                                      |
| #1188            | Preserve body-EID ingestion and its consent checks as neutral core behavior. It creates no integration definition.                                                                                                                                                                                                                                                                                                                                                                                                     |
| #1608            | Preserve the identity coordinator, provider contracts, partner registry, record stores, lookup budgets, and provider defaults. Only the vendor implementations and their default table change crates. The same merge added the shared `/health` and `/ready` contract, which composition failures must keep honoring on every adapter.                                                                                                                                                                                 |
| #1614            | Preserve local answers for identify and batch sync on every adapter. An adapter without a record store answers 501 instead of forwarding those paths to the publisher origin.                                                                                                                                                                                                                                                                                                                                          |
| #1449            | Preserve the ordinary release producer and its input inventory. It finds browser sources and embedded output by crate name, so it must learn the second browser crate.                                                                                                                                                                                                                                                                                                                                                 |
| #1744            | Preserve the Prebid rehost contract. `ts prebid client` packages the publisher's Prebid.js with the embedded installer, and the installer is never served. `external_bundle_url` and both hashes are required whenever Prebid is enabled; the new source also lets an enabled parent leave out all three. A protocol mismatch leaves the publisher's Prebid in control. `[integrations.prebid.bundle]` stays refused. The installer, its prelude template, and the packaging command's Prebid inputs move with Prebid. |
| #1781, #1782     | Preserve the Prebid adapter's registered auction context and its `forwardOnlyEids` on `/auction` requests. The field is neutral request data, so its parser stays in core.                                                                                                                                                                                                                                                                                                                                             |
| #1783            | Preserve Permutive's per-bidder first-party data and its consent and allowlist gates. Core names the Permutive key and field paths today. The split replaces them with the neutral context-key contract described below.                                                                                                                                                                                                                                                                                               |
| #1784            | Preserve `floor_enforcement` on `AuctionSlot` as a neutral auction field.                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| #1936, #1938     | Preserve the canonical-path check on operator asset routes and whole-host origin rewriting. Both stay in core, and neither changes `js_asset_proxy`.                                                                                                                                                                                                                                                                                                                                                                   |

The landed #1209 change fixes the context allowlist and its canonical hashing
path. Closing #1197 does not waive the broader deterministic-serialization
check for other set-valued inputs used by the new fingerprints.

The remaining items are coordinated without making them architectural authority
or automatic prerequisites:

| Item          | Coordination contract                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| ------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| EdgeZero #466 | The external gate for milestone 1. It is approved but not merged, and adds the source and command hooks described below for validate, diff, and push, including the event-publishing push Fastly uses. No released EdgeZero version has them, including the pinned v1.1.0. The 3.0.0 release also needs one hook that #466 does not have, the destination check described in the rollout section. That is a separate request to EdgeZero, filed as [IABTechLab/edgezero#643](https://github.com/IABTechLab/edgezero/issues/643). |
| #1002         | Its alternate release catalog, bootstrap transport, and hard cutover do not enter this design. Independently verified renderer tests may be reused; the release lines must otherwise be reconciled explicitly.                                                                                                                                                                                                                                                                                                                   |

PRs #1052, #1121, #1154, #1185, and #1193 were coordinated in earlier revisions
and have closed without merging. Nothing depends on them. If their work
returns, these rules still hold: diagnostic presentation and state move outward
with GPT, APS-named browser members do not enter core, template caching uses the
one composition and its fingerprint, and external Prebid source selection stays
separate.

PR #1175 and EdgeZero PR #381, the environment-selector work that Fastly config
publication builds on, have both merged and are part of the checkpoint.

This specification partially supersedes the following earlier design documents
only where they conflict with the new ownership, configuration, or fingerprint
contracts:

- `2026-08-10-config-first-auction-provider-architecture-design.md`: its
  provider inventory, selection, and ordering syntax are superseded; reusable
  neutral auction-engine findings remain evidence to reverify.
- `2026-07-15-gam-ts-cohort-attribution-design.md` and
  `2026-08-19-gam-attribution-review-resolution-design.md`: attribution wire
  behavior remains, while concrete GPT code and assets move to their integration
  owner.
- `2026-09-08-1138-per-cookie-template-cache-policy-design.md`: cookie/Vary
  policy remains, while complete-settings fingerprinting is replaced by the
  composition/build digest defined here.
- `2026-07-24-prevent-duplicate-gpt-slot-requests-design.md`: duplicate-slot
  behavior remains, while concrete GPT state and browser ownership move outward.
- `2026-10-30-s2s-eid-collection-design.md` and the identity designs that follow
  it: provider behavior and the core contracts remain. Two statements are
  superseded: that implementations live in `trusted-server-identity-providers`,
  and, from milestone 2, that operators configure them in
  `[[ec.identity_providers]]`.
- `2026-12-04-prebid-bundle-rehost-design.md`: the packaging command, the
  hash-pinned URL, and the protocol guard remain. Its file locations under
  `trusted-server-js` and core are superseded. It also says that a server and a
  Prebid script from different releases are not supported together. The proposed
  rule in "Prebid scripts that an older `ts` packaged" would supersede that
  statement. Its other rule stays: an incompatible change to the server
  configuration or to the shared browser interfaces raises the protocol.

Before extraction begins, all prerequisite fixes in the disposition table must
be present and verified on the implementation branch. Record the source
`origin/main`, any stacked prerequisite commits, the corrected baseline, output
goldens, and the locked EdgeZero revision, then recheck every
baseline-dependent inventory in this document. A rebase that changes relevant
inputs refreshes the affected evidence. Open or previously approved pull
requests never override a decision in this specification merely because of their
review status.

## Rejected Alternatives and Rationale

The following alternatives were considered and are deliberately not part of
the target design. Each rejection is narrow: where review exposed a valid
failure mode, the concern is accepted even when the proposed remedy is not.
The objection and the replacement decision are stated separately so an
implementation cannot quietly reintroduce the rejected mechanism.

- **One crate per integration or an external plugin ABI.** Concrete ownership
  boundaries and independent testability are required; that concern is
  accepted. **Objection:** per-vendor crates, dynamic discovery, or a public SDK
  would multiply dependency, compatibility, release, and governance surfaces
  without a current external consumer. **Decision:** use one statically linked
  Rust integrations crate, one integration-browser crate, per-integration
  directories, and one compile-checked catalog.
- **A separate top-level auction-provider inventory, including APS.** APS does
  provide auction behavior, but it also owns browser, renderer, route, and page
  behavior. **Objection:** classifying APS as only a provider would split one
  implementation's activation and ownership across unrelated top-level
  sections and would make `[integrations]` incomplete. **Decision:** APS is an
  integration that registers several capabilities. Its provider instances live
  below `[integrations.aps.auction.providers.<id>]`, as do provider instances
  owned by other integrations.
- **A config `type`, `kind`, or `implementation` discriminator.** Multiple
  configured instances must be able to reuse one implementation; that concern
  is accepted. **Objection:** an extra discriminator would duplicate the static
  integration ID already present in the TOML path, admit contradictory ID/type
  combinations, and expose internal registration types to operators.
  **Decision:** `[integrations.<id>]` selects the statically cataloged
  integration, while nested instance names identify reusable provider
  configurations. Capability types remain Rust contracts, not configuration.
  The rule covers identity providers too: the `kind` field of
  `[[ec.identity_providers]]` goes away in milestone 2.
- **Keeping a separate identity-provider crate.** Identity providers need their
  own Rust contract, because building a lookup and parsing its IDs is a
  different job from any page or auction hook; that concern is accepted.
  **Objection:** a different contract does not need a different crate. The
  separate crate gives vendor code a second home, a second composition call in
  each adapter that uses it, and its own entries in every alias, lint script,
  and guard. It also keeps provider validation out of the shared configuration
  root, which is why the CLI carries three app-config wrapper types.
  **Decision:** each vendor kind becomes an integration under
  `trusted-server-integrations/src/integrations/<id>/`, listed in the one
  catalog, and registers an identity-provider capability. Core keeps the
  contracts and the coordinator. The old crate is deleted without a re-export
  shim. Every adapter then links the kinds, including Cloudflare and Spin,
  which do not run them; a probe build shows they compile for the Worker target
  and pass its clock lint. A review measurement at `1fe672b55` found that linking
  them adds 8.5% to the Cloudflare release artifact (11,655,067 to 12,640,298
  bytes uncompressed). The repository gates below set the size limit. No Cargo
  feature hides the kinds, because a feature would bring back a per-adapter vendor
  list.
- **Leaving `[[ec.identity_providers]]` outside `[integrations]`.** An earlier
  draft of this revision kept the list where it is, to spare operators who
  configured 2.x identity providers a migration; that concern is accepted.
  **Objection:** milestone 2 already asks every operator to run
  `ts config migrate`, so leaving identity out saves little now and costs a
  second migration and another stored schema later. It would also keep the two
  things this design removes elsewhere, a second vendor inventory and a `kind`
  discriminator. Page behavior was never a condition for being an integration:
  `openrtb` has none. **Decision:** milestone 2 moves the entries to
  `[[integrations.<id>.identity.providers]]` and drops `kind`. `[ec]` and
  `[[ec.partners]]` keep their shape, because they coordinate identity across
  vendors as `[auction]` does for auctions. Provider IDs, which are saved with
  every stored user ID, do not change.
- **Named tables for identity provider entries.** Matching
  `[integrations.<id>.auction.providers.<name>]` exactly would give both
  provider types one form; that concern is accepted. **Objection:** an auction
  provider needs a name because bidder routes refer to it. Nothing in the
  configuration refers to an identity provider. The name would have to be the
  saved provider ID, and today that can be any nonempty text, and a disabled
  entry may share it with an enabled one. The entry also accepts a secret
  reference, and EdgeZero v1.1.0 secret paths can cross an array but not a table
  whose keys the operator chooses. **Decision:** entries are an ordered array,
  with an optional `id` that defaults to the integration ID.
- **Keeping local provider IDs as the permanent global identity.** Stable
  external values while the runtime reads both schemas are required; that concern is
  accepted. **Objection:** local IDs can collide across owning integrations and
  cannot safely key one cross-integration plan. **Decision:** the plan always
  uses `QualifiedProviderId`, while an explicit external label preserves local
  schema-1 values and changes to qualified values only at the schema-2 cutover.
- **Keeping concrete browser integrations in the neutral JS crate or splitting
  them into one package per vendor.** One tested Node dependency graph is
  required. **Objection:** leaving vendor sources in the neutral crate preserves
  the ownership inversion, while per-vendor packages multiply lockfiles,
  resolution rules, and release surfaces without independent consumers.
  **Decision:** use one `trusted-server-integrations-js` Rust/source crate for
  concrete integration browser code and one canonical Node project shared with
  neutral browser core.
- **Keeping the existing mediator trait object unchanged.** One reusable
  mediator implementation and stable fallback behavior are required.
  **Objection:** the existing object couples configuration selection, request
  preparation, transport, response parsing, and provider-specific state, which
  forces concrete knowledge and downcasts across the core boundary.
  **Decision:** use a typed mediator registration, prepared request, and bound
  response parser while retaining the existing wire protocol and the corrected
  fallback policy.
- **An operator-written `[auction] provider_order` list.** Provider priority
  must represent schema-1's globally interleaved lexical order; that concern is
  accepted. **Objection:** a second operator list would duplicate every provider
  identity, permit the inventory and priority to drift, and separate priority
  from the configuration block an operator is reviewing. It would make the
  promised single integrations configuration untrue. **Decision:** schema 2
  derives priority from declaration order in the one `[integrations]`
  inventory. The neutral compatibility model carries a flat legacy sequence so
  schema 1 remains exact; that internal sequence is not a second operator
  syntax.
- **Letting configuration order decide whether `js_asset_proxy` wins.** Earlier
  revisions of this specification chose this. They rejected a first phase for
  `js_asset_proxy` because a hidden one would make the TOML order contract
  false, and they validated the whole rewriter chain per asset instead. That
  concern about hidden behavior is accepted. **Objection:** `main` has since
  settled the question. PR #1501 makes `js_asset_proxy` decide each script URL
  first and makes its replacement terminal, because an asset entry is the
  operator's explicit decision about one URL. Returning to declaration order
  would undo shipped behavior, and no single parent order could reproduce it:
  `js_asset_proxy` runs first among attribute rewriters but after Prebid and APS
  in every other phase. Every configuration with both Prebid and
  `js_asset_proxy` would migrate with a reported reorder. **Decision:** the
  operator asset policy is a named, documented fixed phase that runs before the
  ordered attribute rewriters, in both schemas. CLI order output shows it as a
  phase, so it is not hidden. Declaration order still controls every other
  `js_asset_proxy` capability and every other rewriter.
- **Treating PR #1016 or earlier review statements as design authority.** Their
  code and tests can reveal compatibility constraints, and conflicting in-flight
  work needs an explicit disposition. **Objection:** review or merge status does
  not make a prior proposal correct for this design, and importing its
  architecture would silently expand this spec's scope. **Decision:** current
  behavior is evidence and prior proposals are context. This specification
  records its own ownership, ordering, activation, and rollout decisions and
  records the disposition of incompatible work above.
- **Requiring the Node package and lockfile to move to a common ancestor.** One
  Node project must reliably resolve, type-check, lint, format, test, and build
  both source roots; that concern is accepted. **Objection:** moving the package
  root is not required to meet that contract and would add unrelated
  repository-wide path and automation churn. **Decision:** keep one canonical
  project with explicit, tested resolver and tool-root configuration for the
  sibling sources. Moving the root remains a fallback only if that contract
  cannot be made reliable.
- **A new configuration-status endpoint, public or authenticated.** Runtime settings must be
  loaded and the expected schema must be observable during rollout; that
  concern is accepted. **Objection:** even an authenticated endpoint would add
  a new route, authorization contract, and public support surface unrelated to
  the crate split.
  **Decision:** use the existing `/ready` probe, `ts config diff`, one startup log
  line with the stored schema and envelope hash, and an existing
  settings-dependent response.
- **Separate schema-1 and schema-2 stores with a copy command.** Earlier
  revisions shipped the reader and the schema-2 writer together. A rolled-back
  binary could then not read the new configuration, so the design kept one store
  per schema, copied configuration between them, recorded accepted pairs of
  versions and stores, and froze or paired every edit during the rollback window.
  The concern, a rollback that cannot start, is accepted. **Objection:** Fastly
  has one fixed config key and its runtime cannot name its physical store, so the
  pairs could not be built or observed as described. The store also holds client
  certificates and sandbox limits that a configuration copy would miss. Spin and
  AWS had no supported path at all. **Decision:** keep one store. The binary that
  brings the new format also reads the old one, and it is deployed first. This is
  the order the operator guide already gives for additive keys: binary first, then
  `ts config push`. Going back to a 2.x binary restores the old configuration
  first.
- **A separate release that only reads the new format.** An earlier revision
  shipped the runtime that reads both schemas one minor release before the new
  `ts`, so that the previous binary could always read the store. The benefit is
  real: a rollback of one version would need no configuration change. **Decision:**
  the project owner chose one release. The restore step before a rollback to 2.x
  is documented and tested instead.
- **A build lease around every browser tool.** Earlier revisions put `npm ci`,
  every build, and every test behind one runner that held an atomic directory.
  Two crates sharing one Node project must not install into it at the same time;
  that concern is accepted. **Objection:** each build already writes to its own
  `$OUT_DIR`, so installation is the only shared write. Jobs that inherited one
  lease were not exclusive with each other, process identity does not compare
  across a container boundary, and the Docker build context does not contain the
  runner. **Decision:** keep the operating-system file lock that the build script
  already takes, and have both browser crates take the same one.
- **Filesystem snapshots around EdgeZero config commands.** Config commands must
  validate and serialize the same app-config bytes; that concern is accepted.
  **Objection:** same-directory manifest copies add write
  requirements, can survive process termination, expose operator configuration,
  and require log/path rewriting without freezing every adapter manifest and
  store target. **Decision:** a narrow two-stage EdgeZero typed-config extension
  gives the app the exact source bytes and the effective typed command context,
  providing the required consistency without filesystem snapshots.
- **Hashing resolved secret values into template identity.** Current integration
  configuration changes that alter document bytes must invalidate templates;
  that concern is accepted. **Objection:** current integration secrets authorize
  upstream calls and do not form HTML variants, so hashing their values adds
  rotation churn and sensitive derived material without improving correctness.
  **Decision:** the verified stored-data hash covers secret references. A future
  secret that shapes output must declare a non-secret behavior fingerprint or
  force private output.
- **A second generic per-capability enablement system.** A simple master kill
  switch and precise optional-feature activation are both required; that
  concern is accepted. **Objection:** operator-visible capability kinds or a
  parallel browser/provider activation inventory would recreate the
  discriminator-driven configuration this design is removing and introduce two
  answers to whether an integration is active. **Decision:** `enabled` remains
  the integration master gate, existing typed fields decide which optional
  capabilities are configured, and routes to known-disabled integrations are
  pruned so `enabled = false` remains a kill switch.
- **Silently accepting unknown integrations or providers in schema 2.** Exact
  baseline acceptance must remain exact while schema 1 can still be loaded;
  that concern is accepted. **Objection:** deploy validation already rejects
  unknown IDs and fields, and only the runtime still tolerates an unknown stored
  ID. Extending that tolerance to schema 2 would let a typo become silently
  inactive configuration. **Decision:** the runtime's legacy acceptance belongs
  only to the schema-1 compatibility reader. New source and stored schema 2 fail
  on unknown IDs; only references to an explicitly disabled, known integration
  receive the kill-switch treatment defined below.

## Goals

1. Move every concrete Rust integration implementation out of core, and every
   identity provider implementation out of its separate crate, into one
   `trusted-server-integrations` crate.
2. Move all integration-specific browser sources and artifacts into one
   `trusted-server-integrations-js` crate.
3. Give each concrete integration one Rust directory and, when applicable, one
   same-named browser directory.
4. Keep one explicit compile-checked Rust catalog and discover browser modules
   from integration directories at build time.
5. Let one integration register multiple typed capabilities without a global
   integration-kind enum.
6. Remove concrete integration construction, auction-profile, validation, and
   lifecycle imports from core, and the identity vendors' default values.
7. Make `[integrations]` the single ordered inventory for concrete integration
   configuration, including auction and identity providers.
8. Preserve behavior on the current `origin/main` baseline except for the
   explicitly documented configuration, activation, and ordering changes.
9. Make core compile without depending on either integrations crate.
10. Keep all integrations statically linked; no runtime loading is introduced.

## Non-Goals

This design does not introduce:

- One Cargo crate per vendor.
- External vendor crate injection or adapter-supplied registration.
- Runtime-loaded integrations, dynamic linking, or an ABI.
- A stable public plugin or integration SDK.
- Independent vendor release, compatibility, security-response, or governance
  policies.
- New identity, EC, geo, device, or permission-signal provider systems. The
  existing neutral `ts-eids`/EC flow, managed Prebid User ID behavior, and
  server-side identity providers remain supported. Moving the providers changes
  where their code lives and, in milestone 2, where operators configure them. It
  changes none of their requests, parsing, consent gates, budgets, or stored
  records.
- Identity providers on Cloudflare or Spin. Those adapters link the shared crate
  but keep rejecting a configuration that enables a provider.
- A jurisdiction or permission-policy redesign.
- Client-cycle EC resolution or provider-code allocation.
- Upstream EdgeZero lifecycle, host-evidence, store, or adapter changes. One
  narrow typed-config validation extension is allowed: a source-bytes check and
  a post-parse command-validation callback over the same loaded value, plus a
  read-only check of the destination after each of the two reads that a push makes
  before it writes. It does not change target selection, deployment, storage, or
  adapter behavior.
- New auction protocols, pricing algorithms, notification policies, or
  telemetry schemas. Configuration order intentionally replaces lexical
  provider-ID order wherever deterministic provider priority is observable.
- A reorganization of CLI audit detection that is unrelated to configuration
  validation and composition.

The design adds only capabilities needed to move current implementations. A
future non-OpenRTB provider, external crate, or new provider family requires a
separate design with a real consumer.

## Terms

The following terms are distinct:

- **Integration definition:** the statically cataloged code definition for a
  stable integration ID such as `aps`.
- **Capability registration:** one typed contribution made by an integration,
  such as a proxy, HTML rewriter, JavaScript module, OpenRTB profile, or
  mediator.
- **Integration configuration:** the single ordered operator block at
  `[integrations.<id>]` that activates and configures the definition.
- **Auction provider instance:** one named endpoint and policy configuration
  below an integration, such as `aps.aps-main`. Multiple instances may use the same
  integration implementation.
- **Local provider ID:** the provider name within one integration, such as
  `aps-main`.
- **Qualified provider ID:** the strong, globally unique pair of an integration
  ID and local provider ID, such as `aps.aps-main`, serialized as
  `<integration>.<local-provider>`.
- **Integration registry:** core runtime state containing the enabled page,
  request, response, and browser capabilities in configuration order.
- **Auction plan:** core runtime state containing the validated configured
  provider instances, routes, and orchestration policy.
- **Identity provider kind:** one implementation of core's `ProviderKind`
  contract, such as `id5`. It builds lookups and parses responses; core's
  identity coordinator runs them. An integration registers its kind as a
  capability, under its own integration ID. The generated `pull-sync` kind is the
  one exception: it serves any partner, so no integration owns it.
- **Identity integration:** an integration that registers an identity provider
  kind. There are eight: `connectid`, `criteo`, `id5`, `liveintent`, `liveramp`,
  `sharedid`, `uid2`, and `unifiedid`.
- **Identity provider entry:** one configured use of a kind. Schema 1 writes it
  as `[[ec.identity_providers]]`, schema 2 as
  `[[integrations.<id>.identity.providers]]`. Two enabled entries may share a
  kind when they have different provider IDs.
- **Identity provider ID:** the `id` of an entry. Core saves it with every user
  ID the entry writes and uses it for opt-outs and rate limits. It is never
  qualified or renamed.

An integration is therefore a container for capabilities; it is not itself a
single capability type. The `sharedid` integration is the server-side provider.
Prebid's managed SharedID module stays part of the `prebid` integration.

"Provider" alone means an auction provider in this document. Identity providers
are always named in full.

## Target Workspace Layout

```text
crates/
  trusted-server-core/
    src/
      integration/
        mod.rs
        registry.rs

  trusted-server-js/
    lib/
      package.json
      package-lock.json
      build-all.mjs
      src/core/
      test/core/
    src/

  trusted-server-integrations/
    Cargo.toml
    src/
      lib.rs
      integrations/
        adserver_mock/
          mod.rs
        aps/
          mod.rs
        datadome/
          mod.rs
          protection.rs
          protection_scope.rs
        didomi/
          mod.rs
        ...
        nextjs/
          mod.rs
          rsc.rs
          rsc_placeholders.rs
          rsc_stream.rs
          script_rewriter.rs
          shared.rs
          fixtures/
        id5/
          mod.rs
        liveramp/
          mod.rs
        openrtb/
          mod.rs
        ...
      identity/
        mod.rs
        common.rs
        pull_sync.rs

  trusted-server-integrations-js/
    build.rs
    Cargo.toml
    lib/
      src/integrations/
        aps/
          index.ts
          render.ts
          renderer-document.html
        creative/
          index.ts
        datadome/
          index.ts
        prebid/
          index.ts
          user_id_modules.json
        ...
      test/
        integrations/
        fixtures/
    src/
      lib.rs
      prebid_rehost.js
```

`prebid_rehost.js` is the prelude template that `ts prebid client` puts in front
of the publisher's Prebid.js. It moves from the same place in `trusted-server-js`,
together with the constant for the rehost protocol version.

Every current flat Rust integration file becomes
`src/integrations/<id>/mod.rs`. Restricting the completeness scan to that
directory prevents helper modules from being mistaken for integrations.
Existing nested modules and fixtures stay with their owner. The current
Next.js `rsc_stream` implementation moves; the removed `html_post_process`
module does not return. `openrtb` is a built-in Rust-only, directory-backed
integration adapter that exposes configuration for the current standard
OpenRTB profile without turning the neutral OpenRTB execution engine into
concrete code. The target Rust catalog therefore has twenty-four definitions:
fifteen implementations moved from core, eight identity integrations moved from
`trusted-server-identity-providers`, and the new `openrtb` adapter. The shared
`sdk_url` helper moves to the crate root, outside the scanned directory.

Each identity vendor file, such as `id5.rs`, becomes
`src/integrations/<id>/mod.rs`. None of the eight IDs is used by an integration
today. A definition also carries its vendor's default values, which leave core's
`ec/provider_defaults.rs`. What the vendors share goes to `src/identity/`,
outside the scanned directory: the helpers in `common.rs`, the generated
`pull-sync` kind, and construction of the partner registry and coordinators. The
old crate's dependencies move with it, including the `raw_value` feature of
`serde_json` and the test-only `getrandom` feature of `aes-gcm`.
`trusted-server-identity-providers` then leaves the workspace, and no crate
re-exports its old paths.

JavaScript-only `creative` remains valid without a Rust directory. Rust-only
integrations remain valid without a browser directory. Cross-adapter Playwright
and parity tests remain in `trusted-server-integration-tests`; their paths and
load-order assertions change, but system tests do not become source owned by
one integration crate.

`creative` is the sole fixed, non-configurable browser prelude in this design;
it is runtime support rather than an operator integration. Directory discovery
may build other JavaScript-only assets, but `[integrations]` cannot activate one
unless a Rust definition with that ID registers its browser-module capability.

## Dependency Direction

The Cargo dependency graph is one-way:

```text
trusted-server-integrations ──→ trusted-server-core ──→ trusted-server-js
             │                         │
             │                         └──→ trusted-server-openrtb
             └───────────────→ trusted-server-integrations-js

adapters and CLI ────────────→ trusted-server-integrations
adapters and CLI ────────────→ trusted-server-core
trusted-server-integration-tests ──→ trusted-server-integrations
```

The rules are:

1. Core never depends on either integrations crate.
2. Concrete Rust integrations use public neutral core contracts and domain
   types. An identity integration does not import another integration, or the
   reverse; a value both need, such as Prebid's SharedID cookie settings, passes
   through composition as a neutral type.
3. `trusted-server-integrations` links Rust definitions with generated browser
   modules from `trusted-server-integrations-js`.
4. Integration TypeScript may use the explicit browser-core API, but browser
   core never imports a concrete integration and integration bundles never
   embed a private copy of stateful browser-core modules.
5. The CLI uses the source-validation APIs from
   `trusted-server-integrations`; every adapter uses its single runtime
   composition entry point from that crate. Both phases resolve the same static
   catalog and integration schemas.
6. No adapter reconstructs a concrete catalog or imports `aps`, `prebid`, or
   another integration module directly. The same holds for identity providers:
   no adapter or CLI module names a kind or calls a provider builder.

### Application composition ownership

`trusted-server-integrations` is the application composition root, not only a
directory of implementations. It owns:

- `TrustedServerAppConfig`, the typed operator-facing app-config root used by
  the CLI.
- Source-aware TOML structure validation and ordered integration
  deserialization.
- Aggregation of core and integration secret metadata.
- Integration-owned preprocessing for conditionally active secrets.
- Catalog-aware validation and capability construction.
- Vendor default values for identity providers, and construction of the partner
  registry and both provider coordinators.
- Pure source parsing, structural validation, and deploy-validation APIs used by
  the CLI at the validation level appropriate to each command.
- The public runtime entry points that load a config-store blob and return one
  composed runtime value.
- A structural `SourceConfigView` and a deploy-validated
  `ValidatedSourceConfig` used by non-runtime CLI commands.
- A generic `PartialSourceConfigView<T>` for recovery-oriented commands that
  intentionally type only one owned subtree of an otherwise invalid document.

`TrustedServerAppConfig` contains neutral core configuration plus the ordered
integration-owned source configuration. Concrete integration configuration is
not added to core's `Settings`. Composition consumes the integration portion
into capabilities and returns a neutral runtime `Settings` value containing
only state that core execution engines understand.

### Identity provider composition

Core keeps everything about identity that is not vendor-specific: the
`ProviderKind` and `IdentityProvider` contracts, the coordinator, the partner
registry, record handling, `IdentityApp`, and the `[ec]` settings types. The
composition root supplies the vendor half:

1. **Defaults.** Core keeps the `KindDefaults` type and the code that fills
   unset fields, generates default partners, and gates each known vendor's
   sources behind that vendor's TCF consent. It receives the table as an
   argument instead of reading a static of its own. The values, which are
   vendor endpoints, sources, and TCF vendor IDs, live in each identity
   integration's definition, and composition collects them from the catalog. The
   consent gates use the whole table, whether or not an integration is
   configured or enabled. Today core fills the fields inside its
   `Deserialize` implementation, which cannot take an argument. That becomes a
   normalization step that `TrustedServerAppConfig` runs right after parsing, in
   the source views and in the runtime loader. Every path that parses `Settings`
   must run it, or a provider would reach validation without its endpoint.
   Stored data, `[[ec.partners]]` generation, and the consent gates for unlisted
   kinds do not change.
2. **Per-kind source rules.** Two facts about a kind are code in the identity
   crate today, not entries in the defaults table. They become static data in the
   vendor's definition, next to its default values:

   | Definition data               | Value today                                                           | Applied to                                  |
   | ----------------------------- | --------------------------------------------------------------------- | ------------------------------------------- |
   | `excludes_where_gdpr_applies` | The sources `uid2` and `liveintent` name; no source of any other kind | Every configured entry, enabled or disabled |
   | `writes_stable_uids`          | True for `sharedid`; false for every other kind                       | Enabled entries only                        |

   The first rule must cover disabled entries. It is what withholds a UID saved
   earlier from a reader where GDPR applies, after the operator turns the provider
   off.

3. **Settings from Prebid.** Composition reads the SharedID storage choice and
   the consent-hash format from Prebid's own configuration and passes them to the
   identity code as neutral values. Core's EC engine and settings stop importing
   Prebid types.
4. **Construction.** For an adapter that runs identity providers, composition
   returns core's `IdentityProviders` value: the partner registry plus the page
   and after-response coordinators, as the identity crate's `identity_providers`
   function returns today. The adapter combines it with its own record store and
   rate limiter and calls `IdentityApp::build`, as it does now. Stores stay an
   adapter concern and do not enter composition.
5. **Unsupported adapters.** Each adapter's target descriptor says whether it
   runs identity providers. Cloudflare and Spin say no. Composition for them
   returns the partner registry with no coordinators and rejects an enabled
   provider with the message those adapters give today. The registry comes from
   the same builder as on Fastly and Axum. Today these two adapters build it
   without the per-kind source rules, so the GDPR exclusions start to apply there.
   The result changes only for a configuration with a disabled `uid2` or
   `liveintent` entry, and it only withholds more. It is a listed milestone-one
   change.
6. **Validation.** Building every enabled provider with placeholder secrets, and
   the warning for a partner without a TCF vendor ID, become part of
   `ValidatedSourceConfig`. Whether the selected adapter runs providers becomes
   part of `validate_for_targets`, as does the existing per-adapter auction mTLS
   check. The CLI's `CheckedAppConfig`, `NoMtlsAppConfig`, and
   `ProviderlessAppConfig` wrappers then have no job left and are deleted.

There is no second list of kinds. A definition registers its kind, its default
values, and its source rules together, and the catalog covers all three. A test
checks that every registered kind equals its integration ID and has default
values. Another saves UIDs, disables `uid2` and `liveintent`, and checks that the
saved UIDs stay withheld where GDPR applies. `pull-sync` is
the only kind outside the catalog. Composition adds it directly, as today,
because its entries are generated from `[[ec.partners]]`.

Core keeps one neutral, ordered list of identity provider settings, and
composition fills it. Schema 1 fills it from `[[ec.identity_providers]]`, mapping
each `kind` to a definition the way it maps an auction `profile`. A disabled
schema-1 entry with an unknown `kind` is accepted today and stays accepted: it
keeps its place in the list, has no definition, and builds nothing. Schema 2
fills the list from the integration tables. The coordinator, the partner
registry, and the source and consent rules read that list and behave the same for
both schemas.

Each entry in the list carries one more value, `source_path`: the path the
operator wrote, such as `ec.identity_providers[2]` or
`integrations.id5.identity.providers[0]`. Only error and warning text uses it.
Core's rules print it instead of the `ec.identity_providers` text they hard-code
today.

The public-API snapshot classifies exports as stable neutral contract,
integration-owned facade, or milestone-one transitional delegation. A
transitional export must name its replacement and owning move step; adding one
requires review, and the class must be empty before milestone 1 exits.

The delta allowlist applies only to public items newly added or visibility-
widened by this design and to concrete public paths removed by extraction.
Existing neutral core exports outside the touched integration, auction,
configuration-loading, browser-composition, and lifecycle seams are captured in
a grandfathered baseline snapshot; they need not map to this table and may not
change in an extraction commit. The allowed delta is deliberately
category-sized but not open ended:

| Owner/export class            | Allowed surface                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | Consumer and lifetime                                                                                                                                      |
| ----------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Core stable neutral contracts | Neutral `Settings` subsets; `AuctionPlan` and ordinal-bearing provider/slot/header inputs; OpenRTB profile, compiled profile, prepared exchange-or-skip, consuming bound response parser, and response-admission contracts; bounded backend/body transport; neutral renderer descriptors; route/script claims; request-processing requirements; browser assets; registry builders; verified-envelope/chunk helpers; the existing identity provider, coordinator, partner-registry, and `IdentityApp` contracts; the auction context-key declaration and per-bidder first-party data; and neutral stubs behind `test-utils`. | The integrations composition root and adapters. These are behavior-oriented contracts and contain no vendor configuration or concrete implementation type. |
| Integrations-owned facade     | Source/partial/validated config views, catalog metadata, the runtime composition result, CLI read models, the packaging inputs for `ts prebid client`, and the production catalog test factory.                                                                                                                                                                                                                                                                                                                                                                                                                             | Adapters and CLI. These may expose catalog-backed application behavior but never a concrete `aps`, `prebid`, or other vendor module.                       |
| Transitional delegation       | One named catalog entry or browser path still delegated to its old owner, with its replacement and removal step recorded in the snapshot.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | Milestone 1 only; the class is empty at its exit. No new consumer may adopt it.                                                                            |

Before implementation changes visibility, step 1 generates and commits a
symbol-level delta manifest from the baseline snapshot. Every added, widened,
or removed item must map to one row and record its exact path, owning module,
stability class, direct workspace consumers, and removal condition when
transitional. The expected new entries include the ordinal-bearing auction
inputs and transport-header view; OpenRTB profile, prepared outcome/exchange,
and consuming parser traits; mediator traits; bounded backend/body transport and
response-admission diagnostics; `IntegrationDeclaration`, route/script and
reserved-route claims, and registry construction; renderer descriptor,
`CompiledBrowserAsset`, and `BrowserDocumentAssets`; request-processing
requirements; `ResolvedConfigLocation` and `ConfigurationUnavailable`; the
identity defaults functions that now take a `&'static [KindDefaults]`; the
neutral SharedID storage and consent-hash inputs; the auction context-key
declaration and its neutral per-bidder first-party data type; and neutral
`test-utils` stubs. Core's `KIND_DEFAULTS` static and its
`PERMUTIVE_BIDDER_ORTB2_CONTEXT_KEY` constant are recorded removals. A needed
symbol outside this closed set requires a spec amendment rather than an
unreviewed allowlist addition.

Current `trusted_server_core::integrations::<vendor>` paths are
workspace-internal migration paths, not a compatibility API: imports move
atomically with their owners and the concrete modules are deleted without
re-export shims. The snapshot rejects piecemeal `pub` widening of current
auction/OpenRTB helpers when a smaller neutral DTO or trait satisfies the
consumer, and rejects unrelated changes to grandfathered neutral exports.

The public API has four explicit levels:

1. `SourceConfigView` performs the TOML pre-pass, typed parse, catalog
   resolution, and structural validation. It does not run deploy validation.
   Read-only diagnostics that already require a complete typed root use this
   level so unrelated deployment checks do not become new failures.
2. `PartialSourceConfigView<T>` retains the source document plus one typed,
   command-owned subtree. Recovery-oriented mutators and generators use it when
   their current contract tolerates an invalid unrelated root. It cannot be
   converted into a storage DTO or runtime composition, and each command names
   the only source paths it may read or write.
3. `ValidatedSourceConfig` applies the selected environment overlay, aggregates
   secret metadata, runs every secret-independent integration and
   cross-integration check, serializes the storage DTO, and validates its order
   sidecars. It invokes the same pure auction-plan compiler used at runtime,
   including provider routing, browser/server bidder ownership, mediator
   capability and enablement, and duplicate routes, then discards the
   validation-only plan. A separate pure `validate_for_targets` operation runs
   the resulting plan against the command's resolved target set. For Fastly that
   includes core's `validate_fastly_backend_bound`, which allows at most 160
   distinct backends and today runs only at Fastly startup. Neither path
   creates executable capabilities or attempts to use unresolved secret values.
4. Runtime composition begins after envelope verification, inactive-secret
   preprocessing, and secret resolution. It repeats the shared pure validation
   kernel against resolved values, compiles the authoritative plan, constructs
   plan-dependent capabilities, and returns the final composition.

This distinction makes "runtime-only construction" precise: it does not move
any currently push-time, secret-independent plan failure to startup. Diff and
push have one selected adapter and fail when its target validation fails. The
existing EdgeZero `config validate --strict` meaning is unchanged: it enforces
the manifest-completeness and handler-path checks already owned by EdgeZero.

Trusted Server target-plan validation is exposed separately, as a repeatable
`ts config validate --target <adapter>` option. It needs its own name.
EdgeZero's validate command already has a single `--adapter`, which switches to
checking native store bindings and skips the application configuration
altogether. A second `--adapter` would be a duplicate option, and reusing the
first would skip the checks this option exists to run. With no `--target`, the
command runs target-neutral Trusted Server checks plus existing EdgeZero
validation; with one or more, every selected target is checked and any
target failure makes the command fail. `--target` cannot be combined with
`--adapter` or `--store-bindings`, whose bindings-only mode is unchanged.
Diff and push keep EdgeZero's required `--adapter`. Auction-testing documentation
and smoke commands use the spelling of the command they run.

Operators see these failures through the hooks described below. A failure raised
by the typed value's `Validate` implementation reaches them only as a registered,
fixed text, and most of these failures have none, so today the CLI prints a
generic "failed validation" line. Catalog, identity, plan, and target checks
therefore run in the command hook, whose returned text EdgeZero prints. That text
names the operator's path, the integration or provider ID, and the rule. It never
includes a secret reference, a URL, or another configured value.

A fixture rejected by runtime
composition for a secret-independent reason must produce the same
target-neutral error or the same named target result in the CLI.

The complete source and validated views retain the typed operator configuration
and expose only the data their CLI consumers need: neutral global settings,
ordered integration and qualified-provider metadata, and integration-owned read
models. A partial view retains only its owned typed subtree and the source
document needed for a bounded edit. None is a runtime registry or contains
resolved secret values or executable capability objects.

The runtime value, conceptually `TrustedServerComposition`, contains the
validated neutral `Arc<Settings>`, one `Arc<AuctionPlan>`, the plan-backed auction
orchestrator including the selected mediator, one `IntegrationRegistry`, the
`IdentityProviders` value when the target runs identity providers, the
composed `BrowserDocumentAssets`, the validated deployment target, and a lazy
canonical composition digest. Adapters consume this value; they do not
separately compile the auction plan, construct the orchestrator, rebuild the
integration registry, build identity providers, enumerate browser bundles, or
reconstruct the digest.

The composition is immutable and may live for a request, a Fastly sandbox, or a
bounded adapter cache without changing semantics. Stored capabilities are
`Send + Sync` and request-stateless. Script text buffers, Next.js stream state,
document observations, and other mutable transformation state are created by
per-document factories and live in request/processor state, never in a reused
registry object. Composition work is O(configuration); exact asset hashes are
build-time inputs and template identity is lazy/memoized as described below.

Runtime construction returns
`Result<Arc<TrustedServerComposition>, Report<TrustedServerError>>`. Earlier
revisions also returned a settings-only view beside a failed composition, for
Fastly's JA4 gate and failed-startup finalization. No path needs it now: every
adapter answers a failed startup with a fixed response that reads no settings,
and the JA4 diagnostic is an ordinary route.

Adapter configuration resolution produces one `ResolvedConfigLocation` and one
verified byte source before composition. It identifies the adapter, the logical
store, the config key, and the platform store or binding name when the runtime
knows it. Fastly's does not: EdgeZero links the physical store to a service
version under the logical ID, and the key is always that logical ID. Defaults and
overrides are resolved once by the adapter/EdgeZero boundary; core chunk
reconstruction never re-derives them, and the integrations crate never reads
process configuration.
Root/chunk absence or an unavailable platform read becomes a redacted
`ConfigurationUnavailable` error category. Envelope, pointer, chunk hash,
length, schema, or parse failures remain configuration corruption. The category
is for logs and tests. It does not change the HTTP answer, because the shared
health and startup contract already on `main` treats every failed startup the
same way, and composition keeps it:

| Request to an adapter whose startup failed | Answer on every adapter                                        |
| ------------------------------------------ | -------------------------------------------------------------- |
| `GET` or `HEAD` `/health`                  | 200. Liveness reads no configuration.                          |
| `GET` or `HEAD` `/ready`                   | The fixed 503 startup-unavailable response.                    |
| Any path, publisher-fallback method        | The same fixed 503, whatever category or status the error has. |
| Any path, other method                     | The adapter's existing routing or assembly error.              |

The table covers failures to load configuration, resolve secrets, or build the
composition. On Axum those are the failures that happen inside its startup
initializer. An earlier or later Axum failure, such as a native store that cannot
be prepared, an invalid Geo profile, or a port that cannot be bound, still ends
the process with a non-zero exit before any request is served.

Fastly recovers without a deploy when a config root or chunk has not propagated
yet. In a default build each request gets a new sandbox, which loads the
configuration again. With the `reusable-sandbox` feature, the next request in the
same sandbox retries startup. The other adapters keep their current retry
behavior.

No error includes configuration bytes, store contents, or secret values.

Core retains neutral config-store access, Fastly chunk reconstruction, blob
envelope verification, preprocessing for inactive neutral/global secret
references, secret-resolution primitives, global settings types, and
auction-plan compilation. Today the neutral preprocessor removes inactive
Tinybird token references, disabled EC-partner pull-token references, and the
`secrets.token` reference of a disabled identity provider entry. All three stay
in core. For schema 2, core receives the entries' new location from the catalog,
so it still names no vendor. These helpers accept or return neutral data and never
call the concrete catalog. Adapter-specific readers consume the resolved
location and produce one verified envelope/data value; Fastly chunk
reconstruction remains a core loader helper, while Cloudflare and Spin adapt
their existing binding/KV inputs to the same verified-data boundary. The
integration crate composes it in this order:

```text
config-store bytes
  → core chunk reconstruction and envelope verification
  → application-schema dispatch
  → schema-2 sidecar/map bijection or schema-1 normalization
  → core-owned neutral/global inactive-secret preprocessing
  → catalog-owned integration inactive-secret preprocessing
  → collected core + integration secret references
  ═ first call returns; the adapter reads each secret
  → second call: supplied secret values
  → catalog-aware resolved-value validation
  → core AuctionPlan compilation
  → catalog-aware plan-dependent and core EC-partner validation
  → target validation
  → mediator resolution
  → plan-dependent capability construction
  → identity provider construction, when the target runs them
  → core IntegrationRegistry and orchestrator construction
  → browser asset composition and document fingerprint
  → TrustedServerComposition
```

Composition is two calls because the adapters read secrets differently. The first
call returns the structurally checked settings and the list of secret references
they need. The second takes the resolved values and finishes. Axum awaits each
bounded read between the two; the other adapters resolve them directly. Neither
call reads a secret store.

The second call also takes the facts that only the adapter knows. One is whether
the adapter has an identity record store, which every adapter today passes to the
registry through `with_identity_graph_available` after building it. The deployment
target is the other.

The CLI imports `TrustedServerAppConfig`, the complete, partial, and validated
source views, and pure validation APIs from `trusted-server-integrations`. The
host-only CLI continues to own command dispatch and the direct `edgezero-cli`
dependency; `trusted-server-integrations`, which is linked into every WASM
adapter, never depends on `edgezero-cli`.

The pinned EdgeZero v1.1.0 does not expose enough context for this contract.
EdgeZero therefore gains narrow `run_*_typed_with_hooks` entry points with
source and command hook objects supplied by the downstream caller; their
defaults are no-op. EdgeZero PR #466 proposes them. It is approved but not merged
or released yet. At its head `e88550f1c` the push entry point also takes the event
projection that Fastly
pushes need. The accepted version must keep that. Trusted Server owns the argument
type for `config validate`. It has EdgeZero's own arguments and the repeatable
`--target`, and it passes the targets to the hooks separately. A bindings-only
call goes to EdgeZero unchanged. Each command resolves its adapter set before
either hook: zero or more for validate and the existing one for diff/push. One
exact source read supplies both the raw/source-aware parse and the typed overlay
view, secret checks, command callback, diff, envelope, and serialization; neither
EdgeZero nor a callback may reopen the path. Hook context
contains the command kind, resolved adapter set, app environment-variable
prefix, `--no-env`, EdgeZero's existing `strict` flag, raw path and bytes, and a
borrow of the overlay-applied typed value. EdgeZero invokes command validation
and serializes that same value. Validate, diff, and push therefore cannot
validate one app-config read or typed value and serialize another.

All workspace `edgezero-*` dependencies are then repinned together to one
immutable, reviewed release after v1.1.0 that contains this extension. The
environment-selector work it builds on is already in v1.1.0.
The extension does not alter manifest parsing, target selection,
environment-overlay mechanics, logging, storage, or adapter behavior. It
replaces the filesystem snapshot wrapper entirely: config commands do not write
temporary operator or manifest copies, require a writable checkout, rewrite
logged paths, or rely on destructor cleanup around `process::exit` and signals.
If the extension cannot land and the workspace cannot repin to its reviewed
revision, milestone 1 is blocked rather than restoring the snapshot design.
Diff and push already check two target facts for the selected adapter: whether
it runs identity providers and whether it presents auction client certificates.
Milestone one moves those checks behind the composition root and adds the
remaining target checks: reserved routes and Fastly's backend limit. That is an
explicit milestone-one CLI delta; it does not enable schema 2 or
configuration-order semantics.

Read-only `config ad-templates` and `audit ad-templates` commands load the
effective `SourceConfigView` with the existing optional environment overlay when
they currently require the complete typed root. Mutating or generator commands
load file bytes without the overlay, so environment-only values are never
persisted. Recovery-oriented ad-template generation uses an explicitly bounded
`PartialSourceConfigView<AdTemplateConfig>` against an otherwise invalid
baseline, preserving its current warning and non-disclosure behavior.
"Structural-only" means valid TOML, explicit parent/descendant structure, ID
grammar, and typed parsing of the subtree the command reads or writes; it
excludes unrelated required values, plan compilation, target validation, active
secret values, and publisher-domain deploy checks. Candidate and baseline use
the same selected validation level: a valid candidate is written; an invalid
candidate is refused when the baseline was valid; and an invalid candidate over
an already-invalid baseline retains the current warning and atomic-write escape
hatch without disclosing source values. Final validate, diff, and push always
use the complete `ValidatedSourceConfig` path.

The migration updates ad-template lint/help text and `--explain` rule counts in
the same commit so neither describes `[auction.providers]` or reports a stale
number of checks. Documentation-snippet and exact-message tests pin the new
integration-owned paths and counts.

`ts prebid client` reads no app configuration, needs no checkout, and runs no
Node tool, so it needs no source view. It packages a Prebid.js file that the
publisher already built. Today it takes three inputs from `trusted-server-js`:
the embedded Prebid installer, the prelude template, and the rehost protocol
version. After the switch it takes them from the integrations facade, as one
packaging value. The command's arguments, output files, manifest fields, and
messages stay the same. It still never edits the operator's TOML: it prints the
hashes, and the operator records them with the URL. A test packages one publisher
fixture before and after the switch and expects the same script and manifest,
byte for byte.

`ts prebid server inspect` reads the source with a schema of its own today. It
gets a `PartialSourceConfigView` that covers the Prebid Server providers and the
bidder routes that name them. It keeps what it can do now: inspect a file whose
unrelated settings are incomplete, read only the local file without an
environment overlay, and withhold configured values from errors. In milestone 2
it reads nested providers and qualified references, in declared order, and
reports their new paths. Left as it is, the command would exit 0 and report no
Prebid Server providers for a migrated file that has one, so a test pins that
case. A file in the old shape fails with the migration message.

`ts audit generate` may retain detector and edit metadata for concrete
integrations under this design's audit-reorganization non-goal. That metadata is
not a second runtime schema: audit candidates and final writes are parsed and
validated through `SourceConfigView`/`ValidatedSourceConfig`, and the audit code
does not define activation, defaults, secret metadata, or capability
construction independently.

## Static Rust Catalog and Browser Discovery

### Rust

`trusted-server-integrations/src/lib.rs` declares a small, explicit static
catalog. Each entry names an `IntegrationId` and a crate-private `definition`
function from a same-named directory. Rust compilation checks every listed
module and definition signature. The eight identity integrations are ordinary
entries in this catalog. A host-target completeness test enumerates immediate `src/integrations/<id>/mod.rs`
directories and fails if a valid directory is missing from the catalog or a
catalog ID has no directory. IDs must parse as the `IntegrationId` defined by
this design and must be unique.

There is no directory-local numeric order. Runtime order belongs to
configuration.

This intentionally avoids a Rust build script and generated module
declarations for a twenty-four-entry table. The catalog-completeness test provides
the missing-registration guard without making filesystem discovery part of
compilation.

### JavaScript

`trusted-server-js` and `trusted-server-integrations-js` use one browser Node
toolchain project, one browser lockfile, and one coordinated set of Vitest,
ESLint, Prettier, Vite, and Prebid resolution rules. The canonical project root remains
`crates/trusted-server-js/lib`; `trusted-server-integrations-js` does not add a
second `package.json` or lockfile. Neutral browser sources remain under
`trusted-server-js`; integration sources, owned unit/artifact fixtures, and
owned unit/artifact tests live under `trusted-server-integrations-js`. The
shared configuration does more than include that sibling source root:

- Vite and Vitest resolve bare packages through the canonical project's
  exports-aware resolver. Runtime state is externalized behind the facade; the
  build does not depend on bundler deduplication of stateful entry points.
- TypeScript includes both source roots and supplies exact package paths where
  Node's ancestor walk cannot reach the canonical `node_modules`. Milestone 1
  first adds ambient `?inline`/`?raw` module declarations and a separate
  production config, `tsconfig.production.json`, with `vite/client`,
  `DOM.Iterable`, and the current target. That config starts with today's root. The
  change that creates the second crate adds the second root to it and to the
  Vitest, ESLint, and Prettier settings, together with one small module and its
  test, so that no glob is empty before the first integration moves. It leaves
  `tsconfig.json` alone, because
  that file is an input to the committed trace-console digest. It fixes the
  existing production errors listed below, then enables a no-emit typecheck of
  production sources; legacy Vitest typing is not hidden behind that production
  gate.
- Vitest names the sibling test directory and includes its runtime tests. A
  separate isolated canary command intentionally typechecks a fixture with one
  expected error and asserts that exact diagnostic, so an empty glob or disabled
  source checking cannot pass silently. The canonical package provides a real
  `npm run typecheck` script for both production roots.
- ESLint is invoked from their common ancestor with explicit source globs; it
  does not require moving `package.json`. Prettier always
  receives the canonical `--config` path for sibling files.
- Tests are now the only code that bundles Prebid.js. They build a publisher
  fixture from the `prebid.js` development dependency. Their imports resolve
  through the canonical project and keep the package's `exports` map. The
  exceptions are today's: the exact-path aliases in `vitest.config.ts`, and the
  Prebid sources that the fixture builder names by file. A directory alias that
  bypasses package exports is forbidden.
- Because the current `gpt_bootstrap.js` fails the canonical formatter and
  legacy browser lint rules, it moves unchanged behind one exact-path Prettier
  ignore and one documented, exact-path ESLint legacy override. The shared rules
  are not weakened; modernizing the rest of that file is separate work.

The production typecheck reports eight errors at the review checkpoint. All of
them are type errors only, and their fixes must not change the emitted code's
behavior:

| Where                                           | Error           | Fix                                                                                                                   |
| ----------------------------------------------- | --------------- | --------------------------------------------------------------------------------------------------------------------- |
| `core/types.ts`, duplicate `w` and `h` (four)   | Duplicates      | Remove the second declaration of each                                                                                 |
| `integrations/creative/first_party.ts`, line 17 | TS2339          | Narrow `document.currentScript` to an HTML script element for `src`; an SVG script has no `src` and still yields none |
| `integrations/osano/index.ts`, line 282         | TS2345          | Narrow the already-checked `applicableSections` value to a number array                                               |
| `integrations/prebid/index.ts`, line 2387 (two) | TS18048, TS2339 | Give the seed object a type with a required `userSync` that has an optional `autoRefresh`                             |

Separate build targets emit neutral and integration artifacts directly into
private owner-specific directories below their Cargo `$OUT_DIR` and validate
per-target manifests before embedding them. The GPT integration target bundles
one bootstrap-safe entry point owned by neutral browser source before its own
listener code in the existing tag. This source-level dependency is explicitly
declared and allowlisted in the cross-root import gate; it is not a general
permission to import stateful core facilities. The integration manifest hashes
that neutral entry point and its generated ABI record, so a service change
invalidates GPT output without making unrelated integration source part of the
neutral manifest. No build script reads a sibling Cargo `$OUT_DIR`. The targets
never clean, discover, or copy from one shared `dist` directory.

GPT's bootstrap has its own copy of the claim functions today. Replacing them
with the neutral entry point changes the file's bytes, so it is a second change
after the move. First the file moves with its bytes unchanged. Then a test runs
the old and new versions through the same sequences of claims, renders,
releases, and navigations and compares the resulting state. Only when they match
does the shared code replace the copy, and GPT no longer has a second claim
algorithm. Core's strict adoption rule for the bootstrap switches on in that same
second change. "When each browser change takes effect" describes the order.

Installing dependencies is the only write the two browser builds share. The
existing build script already handles it. It takes an operating-system file lock
on `.tsjs-npm-ci.lock` in the canonical project, checks under the lock whether
`node_modules` exists, and runs `npm ci` only if it does not. Both browser build
scripts call the same helper with the same lock path before they read
`node_modules`. So one of them installs, the other waits, and neither can read a
partial install. The lock is released when the file closes, including when the
process dies. The existing freshness check still fails a build whose
`node_modules` is older than the lockfile, instead of reinstalling under a
running build.

Nothing else takes the lock. Vite, Vitest, TypeScript, ESLint, and Prettier only
read `node_modules`, and a long `dev` or `test:watch` run must not block builds.
Existing `npm ci` steps in CI, the Dockerfile, and scripts stay as they are,
because none of them runs at the same time as a Cargo build. A test starts both
build scripts at once with `node_modules` missing and checks that `npm ci` ran
once and both builds succeeded.

Owner manifests record a digest of their complete artifact-affecting source
inputs and reject stale output.

Out-of-Cargo browser tests do not find the newest Cargo `$OUT_DIR` or read a
shared `dist`. A host-only integration-test artifact exporter links the
integrations composition root, which links both Rust browser crates, and
accepts an explicit test configuration fixture. It writes that composition's
embedded production bytes, IDs, SHA-256 hashes, and load phases to a fresh
caller-selected temporary directory plus a manifest. The export includes GPT
bootstrap, APS renderer document, the neutral finalizer, immediate, deferred,
and standalone assets selected by the fixture. The exporter refuses a
pre-existing output directory and verifies every written hash against the
embedded value. Playwright and initial-render harnesses receive that manifest
path explicitly, verify hashes before evaluation, and fail on a missing or
unexpected asset. CI never stages a second authoritative bundle
set or guesses an output by modification time. The exporter is test tooling,
not a runtime endpoint or operator CLI command.

The integration build discovers all directories containing `index.ts` and emits one
IIFE per entry point. Typed Rust registration and composition classify those built
assets as immediate, deferred, standalone, or packaging input; filesystem discovery
does not select a load phase. An IIFE may call the external versioned browser
runtime facade and therefore is not described as self-contained. Its Cargo build
embeds each output and its SHA-256 hash. CI and browser integration scripts use the
single workspace root rather than maintaining a second dependency graph.
Dependabot's existing browser entry continues to watch this one lockfile; the
existing docs entry is unchanged.

A **packaging input** is embedded but never served. The Prebid installer is the
only one. `ts prebid client` puts it in front of the publisher's Prebid.js, and a
request for `/static/tsjs=tsjs-prebid.min.js` answers 404, as today. It appears in
the owner manifest, the completeness checks, and the release producer's expected
set like any other bundle. It is never part of `BrowserDocumentAssets`.

At the checkpoint no integration uses deferred loading. Prebid was the last one,
and its script now comes from the publisher's own URL through the existing
`/integrations/prebid/bundle.js` tag, which keeps its `defer` attribute. The
deferred phase stays a supported contract with neutral test fixtures, because
removing it is not part of this split.

Canonical npm build, typecheck, lint, format, and test commands include both
source roots explicitly, and CI invokes those commands rather than core-only
paths. A resolution test imports `vitest`, `prebid.js`, and one exported Prebid
module from a sibling integration file. The neutral Rust build script watches
and hashes only neutral source plus shared configuration that can affect its
artifact. The integration Rust build script watches and hashes the integration
source plus the public facade declaration, the declared neutral
first-impression source entry point and ABI record consumed by GPT, and shared configuration that can
affect its artifacts. The production two-root typecheck and other repository
validation commands remain separate validation inputs; they do not make sibling
integration bytes part of the neutral owner manifest. Clean, incremental, and
concurrent build tests change one integration source and prove the integration
manifest is regenerated without spuriously changing the neutral manifest or
observing another build's partial output. Changing the neutral entry point
regenerates GPT's bootstrap artifact and its integration manifest; changing an
unrelated integration leaves both neutral output and GPT's bootstrap unchanged.

PR #1744 removed the npm build of Prebid, `build-prebid-external.mjs`, so the split
moves no Prebid build script. The Prebid User ID registry, `user_id_modules.json`,
is now read only by Prebid's browser code and its tests. It moves with them, and the
CLI no longer needs it. The prelude template `prebid_rehost.js` moves with the
installer. The publisher fixture builder, `test/fixtures/publisher-prebid.mjs`,
stays in the canonical package. It builds a test copy of a publisher's Prebid.js and
runs under plain Node, so it needs that package's `node_modules`. Only its path to
the template changes. The rehost protocol version stays one constant. Both the
packaging value and Prebid's page configuration read it, so the two cannot disagree.
Which versions a packaged script accepts is a separate question, answered in "Prebid
scripts that an older `ts` packaged". Core holds neither the constant nor the
template.

`ts prebid client` still works outside a checkout, as an installed binary. A test
runs it in an empty directory with no `npm` on the path.

When a browser build is required, a missing `npm` or failed dependency setup is
a hard error. There is no option to skip the build and embed old output:
`TSJS_SKIP_BUILD` was removed on purpose, and a build script that finds it set to
`1` still stops with an error. Build scripts emit `rerun-if-env-changed` for
`TSJS_PREBUILT_DIR`, `TSJS_SKIP_BUILD`, `TSJS_TEST`, and every tool environment
variable that changes output, in addition to complete `rerun-if-changed` input
coverage. Every Rust CI
job that can build either browser crate installs the repository-pinned Node
version and dependencies, as the landed #1204 guard already requires.

Two parts of the current build stay with the neutral crate and one must grow.
The trace console's browser sources, manifest, and digest are neutral and stay
in `trusted-server-js`. The release producer in `trusted-server-release` finds
the `trusted-server-js` package, its `OUT_DIR/tsjs-dist`, and
`lib/src/integrations` by name, and it rejects a bundle set that does not match
the source directories. Once the adapters link both browser crates, it verifies
both packages, both source roots, and both output sets, and it fails if either is
missing or comes from another checkout. Release builds keep refusing `TSJS_PREBUILT_DIR`,
`TSJS_SKIP_BUILD`, and `TSJS_TEST` for both crates.

The trace viewer's `v1.js` and `v1.css` have shipped with the same bytes since
release 1.0.0, so those bytes are fixed. A committed digest, `source_sha256` in
`trace-assets-manifest.json`, covers more than the viewer uses: every file in
`src/trace/`, the files that `trace-build-inputs.json` names, and Vite's locked
dependencies. A change to any of them must rerun `npm run build:trace-assets` in
the same commit, or the prebuilt check fails. Only `source_sha256` may change.
The viewer bundles `trace/validation.ts`, so this design doesn't edit that file. A
change that alters the viewer's bytes needs a `v2`, and the build can't publish
one until the trace asset versioning follow-up has landed.

Core serves the integration bundles from `trusted-server-js` until every adapter
uses the composition root, because core must not link
`trusted-server-integrations-js`. Up to that switch, `trusted-server-js` keeps
building and embedding today's full set. The second crate builds the same source
files, nothing serves its output yet, and a test compares the two sets byte for
byte. The switch removes the integration bundles from `trusted-server-js` in the
same pull request.

The release producer follows the same switch. It reads the build results of the
Fastly release build, and before the switch that build doesn't include the second
crate. Requiring it earlier would make every release fail. Until the switch the
producer keeps checking today's one crate, which holds every bundle that ships. It
rejects any file it doesn't expect, so the commit that first builds the finalizer
into that crate also adds the finalizer to the expected set. The switch makes it
require both crates' sets. While browser owners are still moving, it collects the
expected integration bundles from both source roots, and an integration ID that
exists in both fails.

Outside releases, CI may still pass prebuilt bundles to a check build.
`TSJS_PREBUILT_DIR` stays one variable and gains one subdirectory per crate,
`trusted-server-js/` and `trusted-server-integrations-js/`. `build-all.mjs
--out-dir` writes that layout, and each build script reads only its own
subdirectory and requires exactly its own set. The producer checks today that the
browser build script sets no Cargo environment values, and it keeps that check for
both crates. Owner digests therefore travel in a generated Rust file, as core's
template digest does, and not through `cargo:rustc-env`.

Three places in `test.yml` name the browser crate. The prebuilt digest check and
the `release_prebuilt` test selection change in the commit that creates the second
crate, with the release fixtures and the finalizer's entry in the producer. The check on the Fastly build's output directory
changes with the producer, at the switch.

The generated Rust API exposes typed module identifiers rather than accepting
unchecked strings. A Rust registration referencing a missing browser module
therefore fails compilation. JavaScript-only modules are valid and need no Rust
definition.

The explicit Rust catalog and generated browser catalog are independent;
neither inventory is treated as the canonical list for the other.

## Neutral Core Contracts

The neutral contents of `integrations/registry.rs` move to singular
`trusted_server_core::integration`. Core continues to own:

- `IntegrationDefinition` and `IntegrationRegistration` contracts.
- `IntegrationRegistry` and registry execution.
- Proxy, request-filter, attribute-rewriter, script-rewriter,
  HTML-stream-processor, and head-injector traits and contexts.
- Neutral request-preparation and response-finalization hooks.
- Neutral request-processing and response-sharing annotations.
- Neutral browser-asset metadata, byte/hash access, load modes, and composed
  document fingerprints.
- OpenRTB profile registration contracts consumed by the generic plan and
  transport engines.
- Mediator registration contracts consumed by auction orchestration.
- The context-key registration for per-bidder first-party data, with its
  allowlist and consent gates.
- Duplicate route, ID, renderer-type, and capability detection.
- Empty and stub registrations for core tests.

Core does not own a global `IntegrationType` enum. The builder has typed methods
for each supported contribution, and one definition may supply any compatible
combination. The initial methods correspond only to behavior present in the
repository.

An APS definition conceptually registers:

```text
APS
├── proxy capability
├── head-injection capability
├── JavaScript renderer module
└── OpenRTB profile capability
```

Capability multiplicity is explicit. Collection capabilities such as routes
and rewriters may register multiple entries. Single-valued capabilities such as
an OpenRTB profile or mediator may appear at most once per integration
definition; duplicate registration fails composition. Because provider tables
have no profile discriminator, an integration that owns
`auction.providers` must register exactly one OpenRTB profile capability.

Before constructing executable capabilities, each definition produces a pure
`IntegrationDeclaration` from its validated, unresolved-secret source view. It
contains provider/profile facts, mediator presence, browser modules, reserved
inputs, exact or pattern-based route claims, and ordered script-source claims.
These declarations are the shared input to CLI and runtime validation; they do
not allocate clients, read secrets, or execute a rewriter.

A script-source claim is a pure transition
`apply_script_source(context) -> Unchanged | Replace(new_url) | Remove` with its
owning integration ID and source field. `context` carries the exact element and
attribute names, parsed URL, and relevant `rel`/`as` tokens; it therefore does
not confuse arbitrary `src`/`href` attributes with `<script src>` or
`<link rel="preload" as="script" href>`. Every executable native/proxy rewriter
calls the same transition function it declared; there is no separately
reimplemented matcher. The landed #1199 work already gives matchers canonical
URL ownership and one shared positive/negative corpus. The declaration and
execution paths both run against it.

The attribute-rewriter phase has two parts. The first is the operator asset
policy, which `js_asset_proxy` registers through its own builder method. Core
runs it before any other rewriter and treats its result as final: a `Replace`
or `Remove` from it ends the phase for that element. The second part is the
ordered chain, where a replacement becomes the next rewriter's input and a
removal is terminal. This is the behavior `main` has today, with the policy
declared as a capability instead of core matching the `js_asset_proxy` ID. At
most one definition may register it. An `enabled` asset therefore always ends at
its first-party `path` and a `blocked` asset is always removed, for both policy
subjects: script source and script preload. No other integration can change
that, whatever its position.

The script-text phase gets the same two parts, and here the first part is new.
Today both Next.js script stages, the `__NEXT_DATA__` rewriter and Flight
capture, are ordinary entries in the script-rewriter chain, and a comment in the
builder table keeps Next.js ahead of Google Tag Manager. Google Tag Manager
(GTM) must see the snapshot that Next.js records for the same text fragment. If
it runs first, it changes Flight text before Next.js can recalculate the record
lengths, and the page breaks. Schema 2 lets an operator declare the two in
either order, so table order can no longer carry this rule. The design is:

- Core runs a **script capture phase** before the ordered script chain for every
  text fragment. A definition registers its capture stages with a separate
  builder method, in a fixed order within that definition. At most one definition
  may register them.
- Next.js registers both of its stages there: `__NEXT_DATA__` first and Flight
  capture second, as today. The first stage sets the marker that stops the
  second from treating JSON as executable source. Next.js registers nothing in
  the ordered chain.
- The chain receives the capture phase's output. A rewriter in it, today only
  GTM's, keeps its own check of the current fragment's protection snapshot. Both
  integrations live in the new crate, so
  `protects_current_flight_fragment` stays a private function shared by the two.
- GTM still supplies the transform for URLs inside captured Flight data
  (`rewrite_gtm_rsc_span`). Composition passes it to the Next.js constructor when
  GTM is enabled, after every configuration has been parsed, so it doesn't
  depend on declaration order either.

Milestone 1 adds the phase, and its output must equal the baseline's. The
Next.js and GTM test suites then run with GTM declared first and with it
declared last, and expect identical bytes.

One conflict remains, and validation must reject it. If another enabled
integration would remove an `enabled` asset's URL, the operator has asked for
both. Today only Prebid does this: its `script_patterns` remove publisher copies
of Prebid.js so that the managed bundle stays the only one. Validation runs each
enabled asset's `origin_url` through the other enabled integrations' script
claims and fails validate, diff, and push when one returns `Remove`. This is the
current Prebid check, expressed through claims so that core names no vendor.
Startup is covered below. The error identifies the asset index, the element
kind, the participating integration IDs, and the action, and it keeps today's
advice on how to resolve the conflict.

CLI validation and runtime conflict diagnostics never
emit raw original or replacement URLs or configured route paths to stdout,
stderr, or structured logs. Credentials may appear in userinfo, paths, or query
strings, so removing only userinfo or query parameters is insufficient. Full
URLs remain available internally for exact matching and policy enforcement;
this diagnostic contract does not change URL acceptance or rewrite behavior.
Today's Prebid overlap error prints each asset's path and `origin_url`; the moved
check reports the asset index instead.

`disabled` retains the asset definition without registering its proxy route or
imposing an operator script-source outcome. Its own transition is `Unchanged`;
other enabled rewriters may still change or remove the element. This preserves
the existing three-state `JsAssetProxyMode` behavior.

Runtime repeats the overlap check on the stored entry, with one rule for both
schemas. Every push runs the same check, so a conflict in a stored entry means
that a newer binary claims more than the `ts` that pushed it. That is not a
reason to take the whole site down, so startup continues and logs a
sampled structured error with the same non-disclosing fields plus the build ID.
The asset policy still wins, because it runs first and is final. No separate
correction step after the chain is needed. Today a stored entry with this conflict
fails startup, so the milestone-1 change list names the difference. When a newly
declared integration-owned native route collides with an operator asset path,
the asset route is kept and that integration route is dropped with the same
diagnostic. Fixed application routes are never droppable; the paragraphs on
reserved routes below cover them. Native/native and
other configuration errors still fail composition.

Operators find such a conflict before they deploy, not from the log. Each
operator runs the candidate release's `ts config validate --target <adapter>` on
their own source, which applies the candidate binary's claims to it. The 3.0.0
`ts` doesn't accept the old source, so for that upgrade they first run
`ts config migrate` on a copy and validate the result. There the migration report
is what shows an asset conflict, because the migrated copy no longer contains
the asset. The checks need no resolved secret values, because a source-visible
claim may not depend on one. The project has no central list of deployments, so no release gate can
promise to check them all. Inside the repository, the schema-1 golden fixtures
compare this release's reader with the baseline's results for normalized
settings, activation, hook, browser, route and provider order, external labels,
and error types.

`ts config migrate` runs the same overlap check. Reordering cannot resolve a
conflict, so it comments out a conflicting asset table with a preservation and
report block instead of emitting a candidate that will fail. The report says that
the stored entry still has the asset, that 3.0.0 starts on it and logs the
conflict, and that the asset stops being proxied once the migrated file is pushed.
The operator decides what to do about the asset before that push. An asset or a
configured integration path at a reserved route is reported in the same way.

Route claims likewise carry method plus canonical path/pattern ownership and
are derived from pure configuration, including Prebid `script_patterns` and
`js_asset_proxy` routes. Source validation inserts them into neutral routers
using exactly the runtime's HTTP-method partitioning, trailing `/*` to
`/{*rest}` normalization, and pinned `matchit` insertion behavior. A conflict
is a failed insertion, not merely equal source strings or overlapping accepted
URLs. Runtime registry construction calls the same helper. Duplicate routes
therefore fail in `ValidatedSourceConfig`. For a route collision in a stored entry,
runtime uses the operator-asset fallback above, or the rule for configured paths at
reserved routes below. Any other route collision fails composition. A future
integration whose route shape depends on a resolved secret needs a separate
contract; it may not defer an otherwise source-visible route collision to startup.

The same router begins with fixed `ReservedRouteClaim` values. A claim reserves
either a namespace or a single path. Two namespaces are reserved whole, for
every method, in any spelling that `reaches_trusted_server_namespace` and its
admin counterpart recognize:

- `/_ts` and everything beneath it. No integration or operator asset may claim a
  route there, whether or not an adapter serves that path today. This matters
  because Fastly matches integration routes before it answers an unrouted
  `/_ts/` path with its local 404, so an unreserved path would go to the
  integration.
- the denied legacy `/admin/keys` paths.

Core also claims these fixed paths outside the namespaces: discovery, auction,
the legacy page-bids alias, the first-party routes, `POST /verify-signature`,
every `GET` path that starts with `/static/tsjs=`, and `GET` and `HEAD` for
`/health` and `/ready`, which a pre-dispatch hook answers before routing on every
adapter.

The route parity gate still needs the full list of what each adapter serves
inside `/_ts`:

- on every adapter: `/_ts/api/v1/ec`, with the nine methods in
  `EC_ROUTE_METHODS`; `/_ts/api/v1/identify` and `/_ts/api/v1/batch-sync`, which
  answer 501 where there is no record store; `/_ts/consent`; page-bids; the EC
  and EID admin routes; `/_ts/admin/keys/rotate` and
  `/_ts/admin/keys/deactivate`; `/_ts/admin/cache/purge` with every method; the
  request trace console under `/_ts/trace`; and the JA4 diagnostic
  `/_ts/debug/ja4`;
- on Fastly only: the tester-cookie routes `/_ts/set-tester` and
  `/_ts/clear-tester`.

Three dispatch details are part of that list, because router registrations alone
don't show them. Every adapter matches the `/static/tsjs=` prefix inside its
fallback handler, before the integration routes. Cloudflare and Spin match
`/_ts/consent` inside their fallback handler. Fastly checks the operator asset routes (`asset_route_for_path`) after
integration routes and before the publisher fallback.

Claims come from the same typed route declarations that register
fixed handlers; an adapter that cannot use those declarations directly must
provide a route-table parity gate comparing its actual registrations with the
claims by HTTP method, canonical path/pattern, catch-all precedence, and
method fallthrough. A separately maintained list of presumed routes is not a
completeness proof. In particular, every method that can reach publisher
fallback at the cache-purge path must stay intercepted so an unsupported method
cannot forward authenticated admin credentials to the publisher origin; methods
rejected by the adapter before fallback are outside this claim. Target-neutral validation checks the
common set; `validate_for_targets` adds the selected adapter set; runtime uses
the identical combined helper before inserting integration claims.

What a collision with a reserved route does depends on where the colliding path
comes from:

- **A path from the operator's configuration**, such as an asset path or a Prebid
  `script_patterns` entry. Validate, diff, and push reject it from milestone 1.
  That is stricter than today: only asset paths that start with `//` are refused,
  so an asset or a pattern at `/health`, `/first-party/proxy`, or an unused
  `/_ts/` path passes validation. Entries like that can already be stored and
  running, so they don't stop startup, in either schema. Startup logs a warning
  with the asset index or the integration ID, and never the path. Requests are
  answered as they are today. Where the adapter serves a fixed route, that route
  answers, because every adapter checks it first. At an unused `/_ts/` path the
  asset or pattern keeps answering. In schema 2 this can happen only when a newer
  binary adds a fixed route.
- **A route that an integration declares in its own code.** This is a mistake in
  the release and not in anyone's configuration, so composition fails. A test
  composes every definition for every target, so such a release can't be built.

The asset-wins exception applies only to a newly added
integration-owned route competing with an already stored operator asset.

The OpenRTB profile boundary has three stages:

1. `OpenRtbProfileDefinition` is the catalog-level capability. It supplies the
   stable profile ID, default timeout policy, typed configuration compiler,
   endpoint canonicalization and validation, and supported routing policy.
2. `CompiledOpenRtbProfile` is an object-safe, `Send + Sync` immutable profile
   stored as an `Arc` in each provider plan. It exposes only neutral routing
   facts and prepares one provider exchange from neutral auction input.
3. Preparing a provider returns `Exchange(PreparedOpenRtbExchange)` or
   `Skip { metadata }`. `Skip` preserves the current no-impressions/no-transport
   outcome and any profile-specific diagnostic metadata. An exchange contains
   the finalized outbound request, the response size limit, and a boxed,
   object-safe response parser bound to that exact provider and request. The
   parser owns any request-local APS, Prebid, or standard parsing state and
   consumes itself when parsing the response.

The size limit moves out of core's `response_cap`, which picks it by profile
today. The profile sets it and core's transport enforces it: 1 MiB for standard
OpenRTB, and `UPSTREAM_RTB_MAX_RESPONSE_BYTES` (2 MiB) for Prebid Server and
APS. A profile may lower the limit but may not go over 2 MiB, so a new profile
cannot remove the bound. Tests cover a response one byte under and one byte over
each limit.

The prepared exchange lets the core engine retain shared backend registration,
transport, deadlines, notification policy, normalized response handling, and
telemetry. The profile owns request specialization, profile-specific headers,
debug capture, response parsing, diagnostics, and renderer descriptors.

The neutral preparation input explicitly carries the current request facts: DNT, the
consent cookies, User-Agent, Referer, Accept-Language, attested client IP, zone,
consent-filtered identity/EIDs, consent-filtered per-bidder first-party data, routed
demand, logical budget, transport budget, and optional signer. Core constructs that
snapshot, stamps the `QualifiedProviderId`, and owns the generic request/response
envelope. A profile owns only its current branch points and bound parser state;
moving code does not duplicate the shared OpenRTB engine inside each integration.

A profile never receives the raw `Cookie` header. Core reduces it to the
allowlisted consent cookies when it takes the snapshot, as
`PrebidTransportHeaders` does today with `PrebidConsentCookies`, so publisher
session and identity cookies never reach an integration. The extraction tests
send a header with a session cookie, an EC cookie, and consent cookies through
every profile, and assert that only the consent cookies are visible to it.

An `/auction` request may also carry context values, such as audience segments.
`[auction].allowed_context_keys` lists the keys the server keeps. A plain value is
a string list, a string, or a number. Since PR #1783 one key holds more: a
first-party data fragment for each bidder, which Permutive sends. Core names that
key, lists the Permutive fields it admits, and writes the Prebid Server output.
The split divides this work:

- **The integration declares the key.** A definition may register one context key
  for per-bidder data, in code, with a parser for one bidder's fragment. The
  parser decides which fields are admitted and returns core's neutral OpenRTB
  fragment type. Permutive registers `permutive_bidder_ortb2`, and its admitted
  field paths move to its own directory. At most one definition may register such
  a key, and a second one fails composition.
- **Core keeps the gates.** It applies the allowlist, drops a bidder code that
  isn't a valid `BidderId`, and drops a value with no usable bidder. It puts the
  fragments in the preparation input only when `allows_bidder_audience_data`
  permits it for the request's consent. Today the Prebid path makes that consent
  check. In core, no profile can leave it out.
- **The profile writes the output.** Only the Prebid Server profile reads the
  fragments. It writes `ext.prebid.bidderconfig` for the bidders that the request
  routes, with the same bytes as today. A mediator still gets nothing from this
  value in its query parameters.

Today core parses the value whenever the allowlist names the key, even if
Permutive is disabled. To keep that, core takes the declaration from the static
catalog and not from the enabled integrations. Permutive's head script, which
tells the page to send the data, still appears only when the integration is
enabled and the allowlist names the key. Composition gives the definition the
allowlist as a neutral value for that.

Renderer-bearing bids use a neutral, versioned descriptor with
`renderer_type`, opaque payload, and the handler-supplied targeting bid ID. Its
serde representation is byte-for-byte compatible with the existing tagged
`BidRenderer::Aps` JSON. Core may carry and serialize the descriptor, but only
the registered renderer handler interprets its payload or supplies APS/GPT
browser metadata.

Neutral routing policy replaces checks such as `is_prebid_server`. It expresses
only behaviors the generic router needs, including whether `all_eligible` is
allowed, whether trusted stored-request demand is recognized, and how bidder
parameters are admitted. Endpoint policy likewise replaces string comparisons
against profile IDs.

No stage returns `Any`, requires a downcast, or indexes a vendor-keyed side
table. Because the response parser is created by the same profile object that
prepares the request, state from one provider instance cannot be supplied to
another accidentally.

The standard OpenRTB implementation is registered by the built-in `openrtb`
integration. APS and Prebid register their implementations from their own
directories. `adserver_mock` registers the existing mediator capability.

The mediator does not reuse or expose the legacy `AuctionProvider` trait. Its
neutral boundary has three parts:

1. `MediatorDefinition` compiles one integration's mediator configuration.
2. `CompiledMediator` receives the original auction request, the already
   ordered provider responses, and the remaining bounded runtime context. It
   returns a `PreparedMediatorExchange`.
3. `PreparedMediatorExchange` contains the finalized outbound request and a
   bound response parser that consumes the upstream response into the existing
   normalized mediation result.

Core retains mediator transport, deadline enforcement, telemetry, and the
outcome policy that landed with #1203. Dispatch, transport, deadline,
parse, and non-2xx failures are logged and fall back to local ranking. A failed
mediator leaves no telemetry row, because the telemetry adds a mediator row only
when there is a mediator response. This design keeps that; the numeric status
appears only in the log.
It never fabricates a mediator winner, and the original ordered provider
outcomes and locally selected winner remain attributed to their providers. The
current mediator endpoint policy, including
an allowed HTTP endpoint where supported today, is preserved. Its response
correlation remains the current mediator integration identity rather than being
silently rewritten as an auction-provider identity.
`adserver_mock` owns only request construction and response interpretation. The
old mediator use of `Arc<dyn AuctionProvider>` is deleted when its last caller
migrates.

No unused generic `AuctionProviderFactory` extension is added. A provider that
cannot use the current OpenRTB engine will define that additional seam in a
future design.

## Static Catalog and Activation

The explicit static catalog establishes what the binary supports.
Configuration establishes what runs.

Source validation and runtime startup both resolve IDs through the same catalog.
Source validation runs the validation-only plan path described above. At
runtime, after secrets are resolved:

1. Parse `[integrations]` into an ordered sequence.
2. Resolve each ID against the static definition catalog.
3. Ask each owning definition to parse and validate its complete configuration
   and expose catalog-level profile/mediator definitions.
4. Collect enabled integration-owned provider instances into the independent
   flat provider sequence and ask core to compile the single canonical auction
   plan. Collect identity provider entries, enabled and disabled, into core's
   ordered identity list.
5. Construct plan-independent capabilities, then construct plan-dependent
   capabilities such as Prebid bidder ownership, head injection, and mediator
   selection with a read-only `Arc<AuctionPlan>`.
6. Resolve typed browser modules and construct the neutral integration registry
   and orchestrator in configured order.

An absent integration is inactive. Every explicit parent integration table must
contain `enabled = true` or `enabled = false`; there is no integration-specific
default. `enabled` is the integration's master gate, not an assertion that every
optional capability is configured. An explicitly disabled integration may
retain its settings and provider instances but contributes no runtime
capabilities or providers. Configuration cannot activate APS or Prebid through
an auction plan while omitting its parent. References to an absent or unknown
parent fail validation. References to an explicitly disabled, known integration
remain in source as a kill switch: they are omitted from the compiled route or
mediator plan with one aggregated warning and ordered diagnostics. Their IDs,
references, and structure are still fully validated; only active-value
semantics resume when the parent is enabled. No unknown ID is silently treated
this way.

A disabled identity integration still has one effect. Turning it off stops its
lookups, but user IDs it already saved must stay behind the same consent checks.
So its entries stay in core's identity list as disabled entries, exactly as an
`enabled = false` entry does today: saved IDs keep a known owner, and TCF vendor
gates and GDPR exclusions still apply. The parent and entry switches are
combined into one value per entry first, before vendor defaults are applied and
before partners are generated. A disabled parent therefore gives the same result
as disabling each of its entries: `apply_provider_defaults` generates partners
only for enabled entries with default sources. The sources of a disabled entry
go back to browser ingest only where the operator has declared a partner for
them. Otherwise nothing ingests them, as today.

Removing the integration is different from disabling it. The owner is
then unknown, and its saved IDs are withheld. Operator documentation keeps
today's advice to disable a provider rather than delete it while its saved IDs
may still be live.

Provider-owning integrations use the following explicit activation rules. They
do not add capability names or implementation discriminators to operator
configuration.

| Integration          | Enabled configuration                                          | Runtime contribution                                                                                                                            |
| -------------------- | -------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `aps`                | No provider instances                                          | No runtime contribution; retained settings remain structurally validated.                                                                       |
| `aps`                | One or more provider instances                                 | One OpenRTB provider plan per instance plus coupled APS renderer/head/browser support and the mode-dependent proxy required by those providers. |
| `prebid`             | No providers and no `external_bundle_url`                      | No runtime contribution; retained settings remain structurally validated.                                                                       |
| `prebid`             | Provider instances, but no `external_bundle_url`               | Server-side OpenRTB provider plans only; no proxy, rewriter, head injector, managed browser User IDs, or tag for the packaged script.           |
| `prebid`             | Valid `external_bundle_url`, both hashes, and browser settings | Existing Prebid proxy, rewriter, head injector, managed User IDs, and tag for the packaged script, with zero or more server providers.          |
| `openrtb`            | Zero or more provider instances                                | One standard OpenRTB provider plan per instance; zero instances is a valid staged no-op.                                                        |
| `adserver_mock`      | Enabled parent                                                 | The existing mediator capability, independently of provider count.                                                                              |
| Identity integration | No identity entries                                            | No runtime contribution. Validation warns, because an enabled identity integration without an entry does nothing.                               |
| Identity integration | One or more identity entries                                   | One identity provider per entry whose own `enabled` is not `false`, on Fastly and Axum. Cloudflare and Spin refuse such an entry.               |

Thus a current server-only Prebid provider migrates beneath an enabled Prebid
parent without activating Prebid's page/browser behavior. Browser-only Prebid
continues to be selected by the same required external-bundle URL that current
startup validation already uses. The closed browser-only source-field set is
`account_id`, `debug`, `timeout_ms`, `mode`, `relay_soft_vendor_exception`,
`consent_hash_format`, `script_patterns`, `client_side_bidders`,
`excluded_gam_ad_unit_path_suffixes`, and `managed_user_ids`. Any field in that
set whose normalized value differs from its current declared default requires
`external_bundle_url`; merely spelling the current default remains inert and is
omitted at the storage boundary. Runtime applies the same closed-set rule by
presence because stored default-valued leaves have already been omitted. This
prevents a partial browser path while allowing a later binary's defaults to
apply without a repush. An implicit or explicitly equivalent default
script-pattern set alone does not activate or fail.

`consent_hash_format` is in the set although the server reads it. `IdentityApp`
uses it to compute the consent hash stored beside a SharedID, and today it takes
the value from Prebid only when Prebid is enabled, which also means a bundle URL
is present. That condition stays, stated directly: the value counts only while
browser Prebid is active, and SharedID uses the default format otherwise. So
when migration enables a disabled Prebid parent to keep a server-side provider,
a staged non-default value cannot start changing stored consent hashes. The
disabled-Prebid migration golden includes this case.

`external_bundle_url`, `external_bundle_sha256`, and `external_bundle_sri` go
together. Today all three are required whenever Prebid is enabled. An enabled
Prebid parent may now leave out all three, which is the server-only case above.
Setting only some of them still fails validation, with today's message about
`ts prebid client`. `[integrations.prebid.bundle]` stays refused, also while
Prebid is disabled.

Every field of the Prebid source type is classified as browser-only or shared. A
test destructures the type without `..`, so a new field fails to compile until
someone classifies it.

For APS, a configured provider necessarily activates its
renderer support; an enabled APS parent with no provider is a staged no-op.

Requiring the enabled parent is an intentional activation change from the
current split inventory. Today an APS auction profile can activate rendering
support without an enabled `[integrations.aps]` block. After cutover, every APS
provider requires an explicit enabled parent, and its coupled server and
renderer capabilities activate together.

Disabled configuration receives schema-safety validation only: unknown fields,
wrong types, integration/provider ID grammar, duplicates, and secret-reference
name/store-reference/collision/adapter rules still fail. Active-only required
fields and value validators—including ranges, endpoint policy, format patterns,
and cross-field rules—are deferred until the integration is enabled. This preserves current
disabled placeholders such as the example Google Tag Manager container while
preventing malformed structure or secret references from being stored. At
runtime, integration-owned preprocessing removes inactive secret paths before
value resolution, so disabled behavior does not leak into the runtime plan. For
a disabled identity entry, `id`, `sources`, and `tcf_vendor_id` are structural
fields: they are parsed and defaulted as usual, because the retained consent
checks above use them.

Most of this is what `main` does. `validate_disabled_schema` already
deserializes a disabled integration block and forgives only a missing field, so
a wrong type there already fails. Disabled identity entries are the exception:
today an entry with an invalid `settings` value, or with an unknown `kind`, is
accepted and stored. Schema 2 has no `kind`, and it checks the types in a
disabled entry's `settings` like any other disabled block. That is a new rule,
listed with the compatibility breaks. Schema-1 source and blobs keep today's
tolerance.

Each definition implements that split with an owner-provided structural DTO or
parser and a separate enabled semantic compiler. The structural phase names the
fields that may be absent only while disabled and still parses every present
field with its real type; it never classifies a serde error by matching error
text such as `missing field`. Enabling reparses or converts the same structural
value through the semantic compiler, which enforces the deferred required and
cross-field rules. Catalog completeness tests require both paths for every
definition that supports disabled placeholders.

The four adapters share the runtime composition path. The CLI and adapters
share the source/catalog validation rules; runtime and deploy validation cannot
use different catalogs, integration schemas, or plan-input validation.

## One Integration Configuration

### Operator-facing shape

`[integrations]` is the single concrete integration inventory. No `type` field
is added; the table key resolves the statically compiled definition.
The `enabled` field is mandatory on every parent integration table, including
the built-in `openrtb` integration.

```toml
[integrations.prebid]
enabled = true

[integrations.prebid.auction.providers.pbs-main]
endpoint = "https://prebid.example.com/openrtb2/auction"
timeout_ms = 1000
routing = "explicit"
debug = false
test_mode = false
consent_forwarding = "both"

[integrations.prebid.auction.providers.pbs-main.notifications]
suppress_all = false
suppress_seats = []

[integrations.aps]
enabled = true
rendering_mode = "trusted_server"

[integrations.aps.auction.providers.aps-main]
endpoint = "https://aps.example.com/e/pb/bid"
timeout_ms = 800
routing = "all_eligible"
account_id = "example-account"
debug = false
allow_script_creatives = false
```

The parent integration determines the implementation. Integration-owned
providers therefore do not accept `profile`, `implementation`, or
`profile_config`. Common provider fields and integration-specific profile
fields form one typed provider schema owned by that integration.

The common fields are all the ones `ProviderConfig` has today, apart from the
retired `protocol`, `profile`, and `profile_config`. They keep their names,
defaults, and rules, and sit directly on the provider table:

| Field                 | Default               | Note                                                                                         |
| --------------------- | --------------------- | -------------------------------------------------------------------------------------------- |
| `endpoint`            | required              |                                                                                              |
| `timeout_ms`          | the profile's default |                                                                                              |
| `routing`             | `RoutingMode` default |                                                                                              |
| `notifications`       | `NotificationConfig`  | Stays a nested table.                                                                        |
| `allow_insecure_http` | `false`               | Applies to this provider only. Loopback addresses don't need it.                             |
| `mtls`                | `false`               | Needs an `https` endpoint and the Fastly adapter. The certificate slot stays in `[auction]`. |

`[auction] mtls_slot` stays a global setting, because every provider with
`mtls = true` presents the same active slot.

`ProviderConfig` rejects unknown fields today, and the new schema must too. Serde
documents `deny_unknown_fields` as unsupported together with `flatten`, so an
implementation that joins common and profile fields that way could accept a
misspelled field silently. Each provider type has a test with an unknown field
at the provider level and in every nested table.

The legacy `protocol = "openrtb-2.6"` field is also retired and rejected with
migration guidance. Every provider capability in this design uses the existing
OpenRTB 2.6 engine, so repeating its one accepted protocol value adds no choice.
A future non-OpenRTB engine requires a separate capability design rather than a
string switch in this schema.

Multiple named provider instances are supported beneath one integration.

The standard generic path uses the same inventory:

```toml
[integrations.openrtb]
enabled = true

[integrations.openrtb.auction.providers.example-direct]
endpoint = "https://bidder.example.com/openrtb"
timeout_ms = 1000
routing = "explicit"
```

### Identity provider entries

An identity integration nests its entries the way an auction integration nests
its providers. The form differs in one way: entries are an array, not named
tables, for the reasons given under the rejected alternatives.

```toml
[integrations.sharedid]
enabled = true

[[integrations.sharedid.identity.providers]]

[integrations.id5]
enabled = true

[[integrations.id5.identity.providers]]
rate_limit_per_hour = 60

[integrations.id5.identity.providers.settings]
partner_id = 1234
```

- An entry keeps every field it has in `[[ec.identity_providers]]` except
  `kind`: `id`, `enabled`, `endpoint`, `allowed_domains`, `sources`,
  `tcf_vendor_id`, `collect`, `rate_limit_per_hour`, `secrets`, and `settings`.
  Names, value rules, and vendor defaults do not change. The integration ID
  replaces `kind`, and a written `kind` is rejected with that explanation.
- `id` is optional and defaults to the integration ID, which equals today's
  default. It is saved with every user ID the entry writes, so it is stored
  exactly as written and never gains an integration prefix. Two enabled
  entries may not share an `id`, even in different integrations, because they
  would then read and clear each other's saved IDs. That uniqueness check trims
  surrounding spaces before comparing, as today, so `"shared"` and `" shared "`
  are duplicates.
- The entry's own `enabled` stays optional and defaults to `true`. An entry runs
  only when both it and its parent integration are enabled. The two switches do
  different jobs: the parent turns the vendor off, and the entry keeps one of
  several configurations in the file without running it.
- `pull-sync` has no table. It is still generated from `[[ec.partners]]`.

`[ec]` keeps the settings that coordinate vendors, as `[auction]` does:
`identity_budget_ms`, `identity_after_response_budget_ms`,
`pull_sync_concurrency`, `[ec.hashed_email]`, `[[ec.partners]]`, and record
storage. An entry's sources still need matching partners, and enabled entries
still get partners generated for their default sources.

### Global auction configuration

`[auction]` retains settings that coordinate integrations:

```toml
[auction]
enabled = true
timeout_ms = 2000
rewrite_creatives = true
sanitize_creatives = false
mediator = "adserver_mock"

[auction.bidders.example-bidder]
provider = "prebid.pbs-main"
```

Provider references use the canonical `<integration>.<local-provider>` form.
The qualified value is the provider identity used by the compiled plan,
diagnostics, and telemetry. The local provider name may
repeat under different integrations without collision.

Provider identity uses three strong types rather than broadening the existing
local identifier:

- `IntegrationId` matches `^[a-z][a-z0-9]*(?:_[a-z0-9]+)*$`, with a maximum of
  63 ASCII bytes. This permits existing IDs such as `adserver_mock` while
  forbidding dots, leading/trailing underscores, and repeated underscores.
- `LocalProviderId` retains the current
  `^[a-z][a-z0-9-]{0,62}$` grammar; dots are forbidden. Its maximum length is
  63 ASCII bytes.
- `QualifiedProviderId` stores an `IntegrationId` and `LocalProviderId`, parses
  exactly one dot separator, and has a maximum serialized length of 127 ASCII
  bytes.

`QualifiedProviderId` is the internal identity used by bidder routes, provider
plans, and lookup indexes. Its canonical `Display` and serde representation is
`<integration>.<local>`. `ExternalProviderLabel` is the separate validated
string used in auction responses, diagnostics,
telemetry, mediator correlation, and other externally keyed maps: it contains
the legacy local ID for schema 1 and the qualified ID for schema 2. Every such
map is built from an explicit `ExternalProviderLabel -> plan ordinal` index;
label collisions fail validation and no lookup uses `unwrap_or(usize::MAX)` or
map iteration as a fallback ordering rule.

No consumer reconstructs either type with ad hoc string concatenation,
truncates it, or treats a local provider ID as globally unique.

Platform backend names don't involve provider identity. EdgeZero builds a Fastly
backend name from the scheme, host, authority, port, TLS settings, timers, and
client identity, so renaming a provider changes no backend, and two providers
with the same endpoint settings share one, as today. What a target can refuse is
the number of distinct backends. `validate_fastly_backend_bound` allows at most
160, and today only Fastly startup calls it, so the CLI accepts a config that
Fastly then refuses to start. `validate_for_targets` runs that check for
Fastly from milestone 1.

Internal qualified identity and externally serialized identity cut over at
different times. The schema-1 compatibility reader constructs a qualified
internal key but retains the legacy local provider ID for
mediator wire correlation, public `/auction` provider details, ts-debug, and
telemetry. Schema 2 uses the qualified value on those external surfaces. Thus
deploying 3.0.0 over an unchanged schema-1 blob does not split metrics
or mediator correlation; the documented rename occurs only when schema 2 is
pushed. The rollout updates exact-match dashboards, alerts, Tinybird filters,
mediator expectations, and the local template-cache harness before that push.

The mediator selects an enabled integration that registered a mediator
capability. Its settings remain under that integration:

```toml
[integrations.adserver_mock]
enabled = true
endpoint = "https://adserver.example.com/mediate"
timeout_ms = 500
```

## Ordering Contract

No manifest field, filename, alphabetic sort, hash-map iteration, or numeric
priority controls runtime order.

The contract is:

1. Integration order is the explicit declaration order of parent
   `[integrations.<id>]` tables.
2. Each parent integration table must appear before any descendant table. A
   nested auction or provider table cannot implicitly create or position an
   integration.
3. Provider order is the explicit declaration order of
   `[integrations.<id>.auction.providers.<provider>]` tables. Each provider
   parent must appear before descendant tables such as `notifications`.
4. Every parent integration table contains an explicit `enabled` value.
5. Disabled integrations contribute nothing to any ordered phase; remaining
   integrations keep their relative order.
6. Schema-2 plan input flattens providers first by owning integration and then
   by local provider declaration. The neutral plan input nevertheless carries
   one independent flat provider sequence so legacy compatibility can represent
   globally interleaved provider IDs without regrouping them.
7. Every hook list and each immediate/deferred JavaScript list retains
   integration order. When one integration registers multiple hooks of the same
   capability, their relative order is the explicit order returned by that
   integration's definition; the integration remains one operator-visible
   position and does not expose a second priority mechanism. The operator asset
   policy is not in these lists. It is a fixed phase before the ordered
   attribute rewriters.
8. Browser output is neutral browser core first, the existing fixed
   JavaScript-only `creative` prelude second, and configured integration modules
   afterward.
9. The flattened plan sets three things for auction providers: the order in
   which their requests are built and signed, their index in the outbound batch,
   and the order of responses, mediator input, and equal-price ties. With the
   existing strict-greater-than price comparison, the first configured provider
   keeps a tie. The order doesn't stagger the launches: every request leaves
   together in one `start_batch_until` call after all of them are built. Each
   provider's budget, `min(remaining_deadline, provider_timeout)`, is computed
   while its own request is built. A provider later in the order can therefore
   get a slightly smaller budget, but only by the time spent building the
   requests ahead of it, and only when its own timeout isn't the shorter value.
10. Shared browser dispatchers execute immediate handlers by IIFE registration
    sequence and then definition-local registration order. Because immediate
    IIFEs are concatenated in configuration order and must register
    synchronously during evaluation, this sequence is the configured order
    without a second ordinal channel. Numeric priority, lexical handler ID, and
    later wall-clock callbacks are not alternate ordering mechanisms.
11. The identity coordinators receive entries by integration order and then by
    array order within an integration. Generated `pull-sync` entries follow in
    `[[ec.partners]]` order, as today.

Ordered runtime introspection carries the configured ordinal with each
integration and provider. Lookup indexes may use maps, but iterating a
`BTreeMap`, `HashMap`, or alphabetized metadata view never defines or displays
execution priority. CLI diagnostics and registry metadata that show order use
the ordered plan/registration view.

The effective baseline registration sequence is, when each entry is active:

```text
prebid, aps, js_asset_proxy, testlight, nextjs, permutive, lockr, didomi,
sourcepoint, osano, google_tag_manager, datadome, gpt, gpt_diagnostics
```

Milestone-one normalization and schema-one decoding use that complete sequence
for every phase except one. For attribute rewriting, `main` moves
`js_asset_proxy` to the front and makes its replacement terminal, and both
schemas keep that through the operator asset policy phase defined above. The
remaining attribute rewriters chain in the legacy sequence for schema 1 and in
operator-visible integration order for schema 2: a replacement becomes the next
rewriter's input and a removal is terminal. Routes, head injection, and every
other `js_asset_proxy` contribution follow the ordinary order. Overlap tests
cover blocked, enabled, and disabled assets against GPT, Google Tag Manager,
DataDome, Sourcepoint, Permutive, Lockr, Testlight, and Prebid, with
`js_asset_proxy` declared first, last, and between them. They prove that its
position never changes the outcome for an enabled or blocked asset.

The landed #1208 work already makes script-text rewriters receive
the current text produced by the preceding rewriter rather than having
independent `lol_html` handlers repeatedly replace the original chunk. That
composition applies to schema-1 and schema-2 blobs; milestone two changes only
which integration order supplies the already-composed chain. Both Next.js script
stages leave that chain in milestone 1 and run in the script capture phase
defined above, so their place before Google Tag Manager no longer depends on
table order.

URLs inside captured Next.js Flight payloads are rewritten, as they are today:
the origin host becomes the first-party host, and GTM's transform applies when
GTM is enabled. Next.js then recalculates the length of every changed record.
The original payload is kept, for the whole group or the rest of the document,
when that can't be done safely. Examples are a push call that Next.js doesn't
recognize, a malformed record, a record split across payloads where it can't be
rewritten, and a payload over `max_combined_payload_bytes` or the queue limit.
Text and attributes outside the captured payload still go through the composed
chain. The landed #1199
work similarly makes DOM-insertion guards claim canonical parsed host/path
ownership, not substring coincidences in a query string. Built-in ownership sets
are disjoint and tested with exactly one claimant for every canonical URL;
configured order applies to genuinely composable handlers, not to select the
winner of an ownership bug.

Browser load mode remains a lifecycle phase, not a second operator priority:
immediate code necessarily evaluates before deferred code. Config order is
preserved within each phase. An emitted module that imports the dedicated
DOM-registration accessor is marked by the integration build as requiring
initial DOM dispatch; Rust cannot declare or override that fact by hand.
Composition accepts such a module only with `load_mode = immediate`, and its
IIFE must register the handler synchronously before returning. Diagnostics
display each module's derived requirement and fixed load mode so this phase
boundary is visible rather than inferred from timing.

All recovery paths obey the same provider ordinals, and existing stable
plan-index sorts remain. `DispatchedAuction::abandon` already lists the
providers still in flight in batch order, from a `Vec`. The responses completed
before it ran are the one list returned without plan order. Core sorts those by
plan ordinal before the new ordering contract is enabled.

Inline-table and dotted-key shorthand may not define an integration parent or
provider parent. Requiring ordinary table headers makes activation, ownership,
and order visible in one form and lets the pre-pass produce targeted errors.

The `trusted-server-integrations` host-only `source-config` feature activates a
direct optional, non-dev `toml` dependency with `features = ["preserve_order"]`;
the CLI enables that feature. `handlebars` enables only
`serde_json/preserve_order` and is not relied upon. The request is therefore
present for the normal CLI, `cargo install`, and release binaries but absent
from WASM-only graphs. A non-lexical fixture
asserts that EdgeZero's overlay-applied typed integration/provider order equals
the independent `toml_edit` pre-pass order before sidecars are generated. The
integration-owned source model uses ordered map types with explicit iteration
semantics, never `HashMap` or `BTreeMap`, and stored runtime order comes only
from sidecars.

Before typed deserialization, the host-only `source-config` module of
`trusted-server-integrations` parses the source with `toml_edit`. The dependency
and code are feature-gated out of every WASM adapter graph. This source-aware
pre-pass rejects descendant-before-parent declarations, missing explicit parent
tables, and missing `enabled` fields. It then permits the existing EdgeZero
scalar environment overlay; overlays may
replace values but may not create, remove, or reorder integration or provider
tables. Validate, diff, and push inspect app-prefixed overlay variable names
without reading their values into diagnostics and fail when a name targets a
retired auction-provider or integration path; silently ignoring an old endpoint
override is not permitted.

The direct `toml_edit` dependency is pinned to the same TOML 1.1 parser
generation as the workspace `toml` package and EdgeZero's typed parser. Parser
parity fixtures cover otherwise-unrelated valid and invalid TOML syntax so the
pre-pass cannot accept a document the typed path rejects, or reject one merely
because it used an older TOML grammar.

Milestone 2 explicitly upgrades the workspace's direct `toml_edit` dependency
from its current TOML-1.0 generation to the selected TOML-1.1 generation before
the pre-pass lands. The dependency-graph gate asserts the resolved package
version/spec generation in addition to `toml/preserve_order`; the presence of a
newer transitive `toml_edit` does not satisfy this requirement.

Every entry point that accepts TOML uses this pre-pass, including local loading,
CLI validate/diff/push, ad-template diagnostics and candidate validation,
and `ts prebid server inspect`. The integration-test
`generate-viceroy-config` binary also uses the same source parser and schema-2
storage serializer rather than retaining a direct `toml::from_str`/legacy-envelope
path. Its
`retarget_generated_config` step has to change, because it reads an envelope's
data back into the operator type, edits it, and writes it again, and stored
schema-2 data never goes back into that type. With `--app-config`, the generator
edits the source document first and builds the envelope once. Without it, the
generator changes the named leaves in the envelope's JSON and recomputes the
hash, and never builds the operator type. Recovery mutators
may request the structural-only mode described above. Ad-template generation
applies the comparative candidate/baseline rule. This recovery path is not
silently tightened into unconditional full-app validation. EdgeZero's typed mechanics
remain responsible for overlay, validation invocation, diff, envelope
construction, consent, and store writes after the pre-pass succeeds.

The EdgeZero extension uses EdgeZero's existing path and target resolution: an
explicit `--app-config` wins; otherwise the path is
`<manifest-dir>/<app.name>.toml`; diff/push provide their resolved adapter; and
the Trusted Server validate hook receives only the repeatable `--target`
selections, possibly empty. EdgeZero separately retains the manifest-declared
target set for its existing validation and `--strict` checks. Parity
tests cover exact-byte validation and serialization, command/target context,
explicit and default paths, manifest paths with and without parent directories,
concurrent app-config replacement, and `--no-env`. The environment overlay can
replace only scalar leaves already present in TOML; it cannot create an omitted
`enabled` field, integration, provider, table, or array. Operator templates must
contain every leaf intended for overlay.

### Config-store representation

JSON object member order is not an ordering contract. Config push therefore
keeps integration and provider configuration in object maps but adds explicit
order sidecars to the hash-verified blob envelope. This preserves the existing
object paths used by secret metadata while making runtime order independent of
JSON map iteration. `serde_json/preserve_order` is not required and does not
become a workspace-wide behavior change.

Conceptually, the stored representation carries:

```json
{
  "trusted_server_schema": 2,
  "integration_order": ["prebid", "aps"],
  "integrations": {
    "prebid": {
      "enabled": true,
      "auction": {
        "provider_order": ["pbs-main"],
        "providers": {
          "pbs-main": {
            "endpoint": "https://prebid.example.com/openrtb2/auction"
          }
        }
      }
    },
    "aps": { "enabled": true }
  }
}
```

`TrustedServerAppConfig` uses custom serialization at this boundary.
Deserialization accepts the operator TOML table shape after the source pre-pass;
serialization emits object-shaped configuration plus the schema and order
sidecars above. `Validate` checks the sidecar/map bijection even for commands
such as `config validate` that do not serialize. Serialization defensively
checks it again, and runtime loading performs the same check before constructing
ordered settings. Missing, duplicate, extra, or mismatched names fail at all
three boundaries.

This is an explicit asymmetric serde boundary. EdgeZero's typed CLI
deserializes and validates `TrustedServerAppConfig`, then its manual `Serialize`
implementation emits the schema-2 storage DTO. Runtime reads that DTO rather
than deserializing it back into the operator type.

Under `integrations`, the DTO omits absent leaves
and every leaf semantically equal to its declared default, even when the source
spelled it explicitly; defaults are applied only by the reading binary. The
rule stops there. `[ec]`, `[auction]`, and every other global section keep the
serialization they have today, field by field. For example,
`pull_sync_concurrency`, `cluster_trust_threshold`, and `cluster_recheck_secs`
have no `skip_serializing_if`, so they are always stored and stay that way. The
mandatory integration `enabled` field is an exception: every stored schema-2
integration object emits its explicit boolean, including `false`, and the
schema-2 reader rejects an object without it. There is no implicit stored
enablement default and no path that turns a disabled block on by omission.
Default comparison is field-specific and uses runtime canonicalization. For
example, Prebid `script_patterns` use case-sensitive, order-preserving,
duplicate-rejecting comparison after the exact route-pattern normalization used
by `matchit`, because those strings feed both a case-insensitive script-source
matcher and case-sensitive route registration. A field may use set-like or
case-folded default equality only when every declaration, validation, runtime,
and CLI consumer has the same semantics. Disabled
integration blocks remain known-field/type/schema-validated source-shaped
objects, so fields required only when active need not be invented or defaulted
into storage. This extends the repository's existing `skip_serializing_if`
rollback policy: a later binary's new or changed defaults take effect without a
repush, while a newly stored non-default field follows the compatibility rules
below. The retained
`toml_edit` view preserves comments and editing intent for source edits; it is
not serialized into the blob. `integration_order` is always present.
`provider_order` is required whenever the corresponding `providers` object is
present, including when both are empty; both are absent when an integration has
no provider collection.

Identity entries are stored as a JSON array at
`integrations.<id>.identity.providers`. An array keeps its order, so it needs no
sidecar of its own; `integration_order` supplies the order between integrations.
Identity entries are also the second exception to omitting default values. The
stored array holds each entry with its vendor defaults filled in, and the
generated partners stay in `ec.partners`, as they do today. This rule also wins
over the source-shaped rule for disabled blocks: a disabled identity entry, or
an entry under a disabled parent, is stored with its defaults too, because the
retained consent checks need its sources and vendor ID. The settings a disabled
entry leaves out stay out. A release that
changes a vendor's default endpoint or sources therefore does not change a
publisher's entries until that publisher pushes configuration again. The
built-in consent gates are separate and also stay as they are today. They come
from the running release's own table, so a new default TCF vendor ID gates that
vendor's default sources as soon as the release starts.

Later releases may change what schema 2 stores, so each release checks that it
stays compatible with the one before it. The repository keeps a schema-2 corpus:
source files plus the exact bytes the writer produced for them. It holds
minimal, explicit-default, disabled, and full non-default cases for every
integration and provider shape. A generated check maps every stored field and
variant to at least one case, so a new field can't be missed. Three tests run in
a normal checkout, with no older binary:

- The current reader decodes every frozen byte string, with the same normalized
  result, apart from documented default changes. Removing or changing a stored
  field fails here.
- The current parser and writer together produce the same bytes from the frozen
  sources. The previous release's reader can therefore still decode anything that
  doesn't use a new field. The writer fills in vendor defaults for identity
  entries, and a release may change those. So the corpus also freezes the table of
  vendor defaults and the timestamp it was written with, and the test passes both
  in.
- The current reader decodes the frozen schema-1 corpus, for as long as the
  schema-1 reader exists.

From 3.0.0 on, the frozen files can't be regenerated to match a changed writer.
The change that cuts 3.0.0 marks the corpus as published. After that a CI guard
compares it with the merge base, like the guard for published facade snapshots,
and rejects a change to a published file or its deletion. New cases may be added.
The expected normalized results are separate files that the guard doesn't cover,
because a documented default change alters them. Only the change that drops the
schema-1 reader may delete the schema-1 half.

A new stored field follows the policy `ProviderConfig` already documents. It is
omitted at its default, so configurations that don't use it stay readable by
older binaries. Readers reject unknown fields, so an operator who sets the new
field must push a configuration without it before rolling the binary back past
the release that added it. The field's documentation and the changelog say so.
Any other incompatible change needs a new application schema. The release that
introduces it must also read the previous one, as 3.0.0 does.

`trusted_server_schema`, `integration_order`, and `provider_order` are reserved
storage fields. They are generated by serialization and rejected if supplied in
operator TOML.

The schema-2 sidecars are sufficient to derive the neutral flat provider
sequence: iterate `integration_order`, then each present `provider_order`.
Schema 1 instead supplies the independent sequence directly in global lexical
local-ID order before local IDs are mapped to qualified internal keys. The
neutral compiler never reconstructs legacy order by grouping providers under
their owners.

Object-shaped storage keeps secret paths such as
`integrations.datadome.server_side_key_secret_name` valid. Core and integration
secret metadata traverse that resolution view before ordered settings are
constructed. Integration-owned inactive-secret preprocessing also receives the
object-shaped integration entry by ID and removes inactive references; the
shared resolver later writes active resolved values back to the same entry.
Neither searches an `{ id, config }` sequence. End-to-end tests
prove both active DataDome secret fields are presence-checked, resolved, and
removed when inactive. Before storage, EdgeZero's static secret metadata still
validates every reference actually present in source, including a reference
retained under a disabled integration; runtime filtering prevents inactive
value resolution, not source syntax or adapter validation.

Auction provider tables do not contain secret-reference fields in this design
because the locked EdgeZero secret metadata cannot address arbitrary map keys.
Adding a provider secret requires a separate EdgeZero metadata prerequisite or a
fixed, integration-owned non-map path; implementations may not add an
unresolvable map-keyed secret ad hoc.

Identity entries keep their optional `secrets.token` reference, because an array
path can be addressed. Each identity integration contributes one static path,
`integrations.<id>.identity.providers[*].secrets.token`, with optional
segments. No vendor kind reads a token today; the only user is `pull-sync`, whose
token comes from `ec.partners[*].ts_pull_token`. Preprocessing removes the
reference when the entry or its parent is disabled.

The private Rust type names may differ, but the serialized order must be
explicit and covered by compatibility tests across:

```text
trusted-server.toml
  → typed CLI configuration
  → hash-verified blob envelope
  → config store
  → runtime composition
  → Settings, registry, JavaScript lists, configuration digest, and AuctionPlan
```

## Configuration Ownership and Validation

Core retains global settings and auction-orchestration validation. Each
integration owns the typed schema and validation for its full configuration,
including its provider instances and identity entries.

`[ec]` and `[[ec.partners]]` keep their current fields, defaults, environment
overlay names, secret paths, and stored shape in both milestones.
`[[ec.identity_providers]]` keeps all of those in milestone 1 and moves under
`[integrations]` in milestone 2. In both, core keeps the neutral entry type and
the rules that look across vendors: unique provider IDs, one enabled owner per
source, a partner for every source, and the reserved `pull-sync:` prefix. The
owning integration checks what needs an implementation: its settings, and that
each enabled entry builds. Error messages name the path the operator wrote.

`TrustedServerAppConfig` and the static definition catalog live in
`trusted-server-integrations`. The catalog supplies integration parsing,
validation, secret metadata, pre-resolution handling for conditionally active
secrets, and capability construction to both runtime startup and the CLI. Core
exposes its non-integration secret metadata through a neutral helper; the
composition root combines it with catalog metadata. Core also retains its
neutral/global inactive-secret preprocessor for Tinybird, EC partners, and the
schema-1 `ec.identity_providers` tokens, which it already strips from disabled
entries; the composition root runs both core and catalog preprocessors before one
shared resolution pass. For schema 2 the catalog preprocessor strips the token
from an identity entry when the entry or its parent is disabled. Partner secrets
are neutral array paths (`ec.partners[*].api_token` and
`ec.partners[*].ts_pull_token`), so their metadata stays in core. The identity
provider path, `ec.identity_providers[*].secrets.token`, stays in core through
milestone 1 and for the schema-1 reader. Schema 2 replaces it with the
per-integration paths above, which come from the catalog.

For example, DataDome's inactive secret references are filtered by its
definition before the shared secret resolver runs; core's config-payload code
does not retain a DataDome-specific JSON path. Config-store loading, `config
validate`, `config diff`, and `config push` use the same catalog resolution,
schemas, and pure validation functions as the adapters. Only config-store
loading proceeds through resolved-value validation and runtime capability
composition.

Source validation treats secret leaves as key/store references only. It does
not call constructors such as DataDome `try_new` with an unresolved key name;
format and semantic checks on the resolved secret value run only after runtime
resolution. References retained under disabled integrations still receive the
locked EdgeZero name, store, collision, and adapter checks described below.

The DataDome move accounts for every current production coupling rather than
only its response marker: direct HTML-processor state, publisher
template/body/privacy decisions, startup and deploy validation, legacy settings
cleanup, secret metadata and resolved-value validation, and inactive-secret
preprocessing. Integration-owned code moves outward; the neutral processing
requirements and object-shaped secret-resolution view replace the two places
where core genuinely coordinates behavior. Two couplings added since then also
move. DataDome's test-bypass header name leaves core settings: the DataDome
definition declares it as a reserved request header, and core rejects a
trusted-forwarder header that matches it, whether or not DataDome is
configured, as it does today. Axum's startup check, which
refuses a dynamic protection source when native snapshots cannot reload it,
becomes a target requirement that DataDome declares and `validate_for_targets`
and startup both check.

Validation fails for:

- An unknown integration ID.
- A parent integration table with a missing or non-boolean `enabled` field.
- Integration configuration not accepted by its owner under the enabled or
  disabled validation phase defined above.
- A descendant integration or provider table declared before its explicit
  parent.
- Duplicate local provider IDs or duplicate qualified provider identities.
- Two enabled identity entries with the same `id`, an enabled entry with the
  reserved `pull-sync:` prefix, a source with two enabled owners, or an entry that
  contains `kind`.
- A bidder route to an unknown or incompatible provider.
- A selected mediator whose integration is absent, unknown, or lacks the
  mediator capability when enabled.
- Duplicate routes or renderer types.
- A referenced browser module absent from the generated browser catalog.
- An unsupported capability combination.

A disabled integration may retain provider configuration, but every retained
child ID and reference is resolved and structurally validated before pruning;
a typo or missing child fails even while disabled. Active-only semantic checks
remain skipped. A globally disabled auction may likewise retain otherwise
valid enabled integration and provider configuration so operators can prepare
configuration before enabling the auction.

References to an explicitly disabled known integration are retained in a
validated suppression set and omitted from executable capabilities with one
aggregated warning. A pruned bidder route produces the distinct diagnostic
outcome `disabled_by_integration`, not `unroutable`, and its bidder stays
suppressed from Prebid client-side fallback. A selected disabled mediator
intentionally falls back to local ranking with a warning instead of the
baseline startup error; this is an explicit behavior change. This makes
`enabled = false` a one-line integration kill switch without making typos or
absent definitions valid. The global auction switch remains the
cross-integration emergency stop. The design does not add a second generic
capability-specific enablement system; server-only Prebid remains an enabled
parent without browser-activating fields.

## Configuration Migration

This is a deliberate operator-source migration. Ordinary config commands in the
new CLI accept only the new inventory and never define precedence between old
and new source fields. `ts config migrate` is the sole legacy-source entry
point; it transforms one complete old source into a candidate and never treats
that source as deployable input. The runtime temporarily supports two stored
application schema versions only to make deployment safe; it normalizes exactly
one complete stored shape and never merges inventories.

Representative mappings are:

| Previous configuration                                                   | New configuration                                                                                                  |
| ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------ |
| `[auction.providers.pbs-main]` with `profile = "prebid-server"`          | `[integrations.prebid.auction.providers.pbs-main]`                                                                 |
| `[auction.providers.aps-main]` with `profile = "aps"`                    | `[integrations.aps.auction.providers.aps-main]`                                                                    |
| APS provider with no `[integrations.aps]` parent                         | Add `[integrations.aps]` with `enabled = true`                                                                     |
| Server-only Prebid provider with no Prebid browser block                 | Add `[integrations.prebid]` with `enabled = true`; omit `external_bundle_url` and browser-only fields              |
| Existing browser Prebid block with `enabled = true`                      | Retain its browser fields and nest any server providers beneath the same enabled parent                            |
| Any retained integration parent that relied on a default                 | Add an explicit `enabled = true` or `enabled = false`                                                              |
| A standard profile provider named `example-direct`                       | `[integrations.openrtb.auction.providers.example-direct]`                                                          |
| `[auction.providers.<id>.profile_config]`                                | Flattened into the owning integration's provider table                                                             |
| `protocol = "openrtb-2.6"`                                               | Remove it; the registered provider capability fixes the protocol                                                   |
| A provider's `allow_insecure_http` and `mtls`                            | Unchanged names and values, on the provider's new table                                                            |
| `[auction] mtls_slot`                                                    | Unchanged                                                                                                          |
| Bidder route `provider = "pbs-main"`                                     | `provider = "prebid.pbs-main"`                                                                                     |
| `[[ec.identity_providers]]` with `kind = "id5"`                          | `[integrations.id5]` with `enabled = true`, and one `[[integrations.id5.identity.providers]]` entry without `kind` |
| `[ec.identity_providers.settings]` and `[ec.identity_providers.secrets]` | The same tables under the entry's new path                                                                         |
| An identity entry's written `id`                                         | Unchanged, never qualified                                                                                         |
| `[ec]` budgets, `[ec.hashed_email]`, `[[ec.partners]]`, and pull sync    | Unchanged                                                                                                          |

Milestone 2 includes `ts config migrate [--dry-run] [--accept-reordering]` plus
repeatable `--discard-unknown-integration <id>`. The command is a
comment-preserving `toml_edit` transformation, never a push. It:

- rejects mixed old/new inventories and operates on one complete legacy source;
- detects every legacy integration table that is not a known schema-1 ID before
  transforming known parents. Dry-run reports each unknown table's ID and
  source location, but never prints its values or an exact preservation block
  to stdout or logs; the source file remains untouched, and the command exits 1.
  A normal run refuses to write unless the operator explicitly names each ID
  with repeatable `--discard-unknown-integration <id>`; the report records that
  irreversible discard without printing values. Unknown data is never silently
  dropped or emitted as an invalid active schema-2 table;
- maps every profile to its owning integration, flattens `profile_config`, drops
  the fixed protocol, qualifies cross-integration references, and creates each
  required parent before its descendants;
- first derives the complete legacy flat provider sequence in lexical local-ID
  order. Every table under `[auction.providers]` counts, also while `[auction]`
  itself has `enabled = false`, as in the shipped example. Schema 1 has no switch
  on a single provider, so all of them run once the auction is on.
  Parents that own at least one provider are promoted to a prefix
  before `js_asset_proxy`, ordered by the first occurrence of one of their
  providers in that sequence; each parent's provider tables retain their legacy
  local order. If each owner's entries were contiguous, this exactly preserves
  legacy priority. If owners were interleaved, grouping is unavoidable: the
  report prints every old and new ordinal and every reordered pair, then asks
  for confirmation before writing. Remaining parents follow the frozen legacy
  hook sequence `prebid, aps, js_asset_proxy, testlight, nextjs, permutive,
lockr, didomi, sourcepoint, osano, google_tag_manager, datadome, gpt,
gpt_diagnostics, openrtb, adserver_mock`, excluding promoted entries and
  filtering to configured entries. This does not preserve the previously
  cosmetic order of legacy `[integrations.*]` tables. The asset policy phase is
  the same in both schemas, so migration never reports `js_asset_proxy`'s
  attribute rewriting as reordered. First-occurrence grouping is a
  deterministic compatibility policy, not a claim to minimize pair
  inversions. After selecting parent order, migration compares the frozen
  schema-1 order with schema-2 order for every comparable capability phase,
  including Rust hooks, immediate browser evaluation, DOM insertion, routes,
  rewriters, head injection, and providers. The report prints each changed pair
  and old/new ordinal even when provider order itself was preserved;
- moves each `[[ec.identity_providers]]` entry to the integration named by its
  `kind`, drops `kind`, and leaves every other field and comment as written. It
  adds no `id`, because the default is the same. It creates the parent with
  `enabled = true` if at least one of its entries runs today, and
  `enabled = false` otherwise, and keeps each entry's own `enabled`. New identity
  parents follow every other parent, in the order their kinds first appear, so no
  existing phase is reordered. If entries of one kind were not next to each
  other, grouping changes the lookup order and the order of the generated
  partners. For example, `custom-id5` (kind `id5`), `criteo`, `id5` becomes
  `custom-id5`, `id5`, `criteo`. The report lists each reordered pair, of entries
  and of partners, for acceptance like any other reorder. Partner order matters
  for one more reason, which the report names: the mirror cookie takes user IDs
  in partner order until it reaches its size limit, so a new order can change
  which IDs fit. A disabled entry with an unknown
  kind is accepted today but has no integration to move to, so it is a manual
  edit;
- writes explicit `enabled` using a frozen table of the baseline defaults rather
  than guessing one value for every integration; the baseline-true set is
  Prebid, GPT, Didomi, Lockr, and Permutive, and retained blocks for other
  integrations remain false unless legacy server activation requires an
  enabled parent;
- handles server-only Prebid and implicit APS activation explicitly, and warns
  before enabling a retained disabled APS block whose `rendering_mode` would
  change renderer-route behavior;
- for a server-only Prebid migration, enables the parent and comments out every
  present non-default browser-only field. Explicit current-default values such
  as `debug`, `timeout_ms`, or an empty bidder set may remain because validation
  treats them as inert and storage omits them. It always comments out a staged
  `external_bundle_url` and its two hashes; the report says “browser Prebid stays
  off” and names every edit.
  The emitted candidate must pass the normalized activation validation;
- prints old-to-new environment-overlay variable paths. Migration warns and
  maps stale names when possible; `--no-env` skips even the environment-name
  scan and reports that it did so. Ordinary validate, diff, and push fail any
  app-prefixed variable that still targets a retired path;
- preserves file permissions and uses the existing permission-preserving atomic
  writer. Immediately before its atomic replacement, it compares the current
  file's exact bytes and file identity with the bytes and identity read for
  migration. An edit, replacement, or disappearance observed while the operator
  was reviewing the prompt aborts without writing and asks the operator to
  rerun migration. This is optimistic conflict detection, not an atomic
  compare-and-swap against unrelated editors: an external edit in the narrow
  interval after the final comparison can still race with rename. The command
  reports that limitation before an in-place write; accepting a prompt does
  not waive the final comparison.

An interactive write prints all old/new ordinals and reordered pairs and
prompts unless `--accept-reordering` was supplied. That flag covers any changed
comparable provider, hook, or browser phase caused by grouping or parent
promotion, not only provider-pair changes. A non-interactive write refuses such
a result without the flag. It does not waive unknown-integration discard, which
requires the per-ID option above. Dry-run never prompts and never writes. It
keeps the entire candidate in memory and emits only redacted IDs, locations,
ordinals, and decisions, never source, transformed configuration, or overlay
values. It exits 0 for a valid candidate needing no unaccepted decision, 1 when reorder
acceptance, unknown-table disposition, or another reported manual edit is still
required, and at least 2 for invalid input or tool failure. An asset that another
integration would remove is one such manual edit: migration comments out the
asset table and reports the exact decision, because no reorder resolves it. An
asset or a Prebid script pattern at a reserved route is another. The stored entry
keeps working with either one until the migrated file is pushed, and the report
says so.

For migrate, validate, diff, and push, `--no-env` skips both overlay values and
the stale environment-name scan and reports that the scan was skipped. Without
it, an app-prefixed variable targeting a retired path is a validation error.

Missing-`enabled` diagnostics name the exact old default even when operators
migrate by hand. An exact golden test migrates the shipped example and proves
that its current-default Prebid browser values remain inert, that non-default
values and any staged URL and hashes stay commented, and that
the result passes the check described below. A second golden covers a disabled
Prebid block with a staged URL and a non-default `consent_hash_format`, plus an
active legacy Prebid Server provider that sets `allow_insecure_http` and `mtls`,
with `[auction] mtls_slot = "green"`. A third covers identity entries: a custom
`id`, a disabled entry, two entries of one kind, and a pull-sync partner. With
the entries of each kind next to each other, the migrated file must produce the
same core identity list, partner registry, and consent gates as the original, in
the same order. A fourth separates two entries of one kind. It compares the
entries, partners, and gates as sets and checks that the report names exactly the
pairs that changed order. The shipped example,
`config init`, audit drafts, operator guides, and environment-overlay examples
contain a complete migrated shape.

Migration checks its own candidate before writing, but not with everything that
`ts config validate` runs. It checks structure, the types and rules of every
active setting, activation, references, and script-policy overlaps. It skips the
deploy checks, such as the one that rejects template values. The shipped example
fails that check on purpose (`deploy_placeholder`), before and after migration.
The report tells the operator to run `ts config validate` next.

Old `[auction.providers]`, `profile`, `profile_config`, and `protocol` fields
fail with an actionable message naming the new integration-owned location or
instructing the operator to remove the fixed protocol. `[[ec.identity_providers]]`
fails the same way and names `[[integrations.<id>.identity.providers]]`. A mixed
old/new operator configuration also fails. There is no deprecation interval for operator TOML.
The temporary old-blob reader is not an accepted source format and does not
make old fields valid in the new CLI.

Examples, integration fixtures, environment-overlay tests, CLI documentation,
and operator guides migrate in the same change.

### Stored schema and rollout

The EdgeZero `BlobEnvelope` version describes EdgeZero's envelope and canonical
hash rules; it is not a Trusted Server application-schema version. Both old and
new data therefore remain in envelope version 1. New data carries
`trusted_server_schema = 2` inside `data`; absence of that field identifies the
existing stored shape during the transition. Unknown application schema values
fail before secret resolution.

One shared legacy DTO-to-neutral converter serves both the milestone-one source
normalizer and the schema-one stored-blob reader. The two callers keep the
baseline's different strictness. The source normalizer rejects unknown
integration IDs and fields, as deploy validation does today. The stored-blob
reader accepts everything that the baseline typed loader plus runtime validation
accepts. It also accepts one thing that the baseline refuses: the script overlap
described with the asset policy, which it logs instead of failing. Unknown
integration IDs are ignored with a warning, integration-specific omitted
`enabled` fields retain their baseline defaults, implicit APS activation
remains, and providers enter the independent flat sequence in global lexical
local-ID order. Identity entries keep their array order and their `kind`. Both
callers decide which integration IDs are known from a frozen list of schema-1
IDs, not from the catalog. `[integrations.id5]` and `[integrations.openrtb]` are
new in schema 2, so in schema 1 they stay unknown even though the catalog has
definitions with those IDs. New schema-2 strictness is never applied
retroactively to an unchanged schema-one blob.

The application-schema marker stays at the data root. Every reader rejects a
value it does not support. A 2.x binary rejects the marker itself, because
`Settings` denies unknown fields, so it answers 503 instead of serving with a
misread configuration.

#### Releases

The new configuration ships in one release, with the runtime that reads it, the
new `ts`, the migration command, and the destination check.

| Release         | `ts` accepts       | `ts` writes | Runtime reads   | What operators do                                                                                                                                  |
| --------------- | ------------------ | ----------- | --------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| 2.x, today      | The current source | Schema 1    | Schema 1        | Nothing.                                                                                                                                           |
| 3.0.0 (major)   | The new source     | Schema 2    | Schemas 1 and 2 | Deploy the binary, run `ts config migrate`, then push.                                                                                             |
| A later release | The new source     | Schema 2    | Schema 2        | Nothing, if they have pushed since they moved to the new source and, under the proposed Prebid rule, packaged a new Prebid script with a 3.x `ts`. |

The upgrade is still two separate steps for an operator. The 3.0.0 binary starts
on the stored schema-1 entry, and nothing forces the push that follows. The
runbook recommends running 3.0.0 on the old configuration until the operator is
sure that they won't go back to 2.x, because until that push a rollback needs only
the binary. An operator who must change a setting in that time edits the old
source and pushes it with the 2.x `ts`, because the 3.0.0 `ts` no longer accepts
that source. The 2.x `ts` knows only the 2.x claims, so the operator first repeats
the check from before the upgrade: `ts config migrate` from 3.0.0 on a copy, then
`ts config validate --target`. A conflict that slips through is logged at the next
start and doesn't stop the site.

Milestone 1 changes no configuration. It can ship in an ordinary 2.x release or
inside 3.0.0, and nothing requires either.

The project follows Semantic Versioning. This release stops accepting every source
file that has an auction provider or an identity provider, with no deprecation
interval, so it is a major release. It is 3.0.0 unless another breaking change takes
that number first, and then it takes the next major number. The latest release is
2.0.0. `[Unreleased]` in `CHANGELOG.md` can't show whether another breaking change
is waiting, because it still lists entries that shipped in 1.2.0 and 2.0.0. The
changelog entry for this release states the upgrade order, binary first and then
configuration, and the restore step before a rollback to 2.x.

#### Why one store is enough

A push replaces the stored entry in place, as every push does today. No store is
copied, no service version gets its own copy of the configuration, and no edit
has to be written twice. Everything else in a config store stays where it is,
such as Fastly's mTLS certificates and host lists and the sandbox limits. `ts
config gc` doesn't change.

EdgeZero also leaves little choice. Its Fastly push accepts one logical key for
every target, and the Fastly runtime isn't told which physical store it reads.
Two parallel generations would need a second physical store, a second service
version for every edit, and a copy of all the unrelated entries.

#### Destination check

The release needs one safeguard: the first schema-2 push must not reach a store
that a binary older than 3.0.0 still reads. `ts config push`
can't see which binaries read a store, so it asks the operator to confirm, once
for each remote store.

EdgeZero reads the stored entry twice. The first read comes before the diff and
the consent prompt. The second comes right before the write, because someone else
may have pushed while the prompt was open. Today a change found by the second read
only logs a warning, and the push writes anyway. So the check runs after each
read, on the state that this read returned, and a refusal stops the push before
any write.

This needs a new EdgeZero hook. After each read, it passes the application the
adapter, the logical store and key, whether the push is `--local`, `--staging`, or
a dry run, and the state of the stored entry, and it lets the application refuse.
EdgeZero PR #466 does not provide this. It is a separate request,
[EdgeZero #643](https://github.com/IABTechLab/edgezero/issues/643), and
3.0.0 waits for it. Trusted Server does not read the store on its
own to work around the gap, because a third read could see yet another state.

| Stored entry                                                      | Result                                                                                                                                                                                                    |
| ----------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Any, in a push that writes a local file                           | Allowed. That is every push with `--local`, and every Axum push, because EdgeZero writes the same local file for Axum with or without `--local`.                                                          |
| Schema 2                                                          | Allowed. This is every push after the first.                                                                                                                                                              |
| Schema 1                                                          | Refused without the confirmation flag. The message says to deploy 3.0.0 or newer first.                                                                                                                   |
| Missing key or missing store                                      | Refused without the flag, because nothing shows which binaries use this store. The message says that a new service passes the flag here, and that no binary older than 3.0.0 may be linked to this store. |
| Corrupt, or its hash doesn't match                                | Refused without the flag, because its schema is unknown.                                                                                                                                                  |
| Unreadable, as on remote Spin, where EdgeZero cannot read entries | Refused without the flag, on every push. This is Spin's supported path, including for a kill switch.                                                                                                      |

The working name of the flag is `--confirm-schema-2-cutover`. It answers only this
question and skips no validation. `--yes` does not imply it. A staging push
follows the same table against the staging store. If staging shares production's
physical store, a staging push replaces the entry that production reads, so there
the flag also stands for production's binaries. A dry run reports that the flag
would be needed and exits 0. Remote Spin is the exception: EdgeZero already refuses
a dry run there, because it can't read the entry. Each row has a test that also
checks that a refused push left the entry unchanged.

A missing entry doesn't prove that a store is unused. A service on an old binary
can already point at it, for example before its first push or after its entry was
deleted. So the first push of a new service needs the flag too.

Both reads use the same table. If the first read finds schema 2 and the second
finds schema 1, a corrupt entry, or nothing, the push is refused unless the
operator gave the flag. That protects a rollback: when an operator restores the
old configuration while another push waits at its prompt, the waiting push can't
overwrite it. A dry run has only the first read, and an unreadable store has no
second one. One gap stays. EdgeZero's write isn't conditional, and its lock covers
one checkout, so nothing notices a push from another machine that lands between
the second read and the write.

EdgeZero's `config-push-fastly` GitHub action builds a fixed `ts config push`
command and has no input for the flag. An operator who publishes with that action
makes the first schema-2 push to each store from a terminal. After that, the
action works as it does today. Until then it fails and writes nothing.

An older `ts` can still write schema 1 after the cutover. That does no harm while
the runtime reads both schemas, so nothing blocks it and no special event reports
it. The next push from the new `ts` is a schema-1 replacement, and it asks for the
flag again.

#### Order on each adapter

The first schema-2 push to each remote store needs the confirmation flag, on
Fastly, Cloudflare, and Spin. After that, only Spin needs it on each push. Axum
pushes never need it.

This table is for upgrading a service whose store already has an entry:

| Adapter           | Order                                                                                                                                                                                                                                                                                                                                |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Fastly            | Activate the service version with the new binary, push, then wait for the config store to propagate. A reusable sandbox keeps the settings it loaded until it drains.                                                                                                                                                                |
| Axum, development | Replace the local file and restart the process.                                                                                                                                                                                                                                                                                      |
| Axum on AWS       | Two applies. First roll out the 3.0.0 image or newer. Then export the schema-2 envelope with `ts config push --adapter axum --local` and publish it to AppConfig with Terraform, naming the running image in the confirmation input described below. Tasks read AppConfig only at startup, so the second apply also needs new tasks. |
| Cloudflare        | Deploy one Worker version with the new code and the new `TRUSTED_SERVER_CONFIG` value. The runtime reads only that variable, so a KV push alone changes nothing. The value is built from the pushed envelope as `docs/guide/cloudflare.md` describes, and the nested JSON shape stays the same.                                      |
| Spin              | Deploy the component, then push to its KV store with the flag.                                                                                                                                                                                                                                                                       |

A Fastly store with no entry yet needs the opposite order, for a new service and
for a new staging store. A managed deploy reads the linked entry before it
publishes, also when event delivery is off, and a missing entry blocks it. So the
operator does this instead, as `docs/guide/cli.md` already says today:

1. Provision the physical config store.
2. Push a base configuration with no platform event destinations. With the 3.0.0
   `ts` this writes schema 2, so it needs the flag. Passing it is correct only if
   no version older than 3.0.0 is linked to that store.
3. Run the managed deploy of 3.0.0.
4. Turn on event destinations once that version serves.

If an older version is linked to the empty store, the operator pushes the first
entry with that version's `ts`, from the old source, and then follows the upgrade
table.

Either way the deploy reads only the `events` and `telemetry` sections of the
stored entry. Both schemas keep them in the same place, so the 3.0.0 `ts` can
deploy over a schema-1 entry.

#### The check on AWS

The destination check can't cover AWS. `--local` writes only the export file, and
EdgeZero's own push refuses AWS-bound stores. So the Terraform example,
`deploy/examples/native-aws-workload`, gets its own check when it plans.

The example takes one new input, working name `schema_2_confirmed_image`. It holds
the digest-pinned application image that the operator confirms can read schema 2,
and it is unset by default. When the supplied envelope carries the
`trusted_server_schema` marker, the plan fails unless this input equals
`application_image`. An envelope without the marker needs no confirmation. A new
deployment that starts on 3.0.0 sets the input in its first apply. The example's
existing envelope check stays as it is, because schema 2 doesn't move
`publisher.domain` or `ec.storage`.

Terraform evaluates the condition in every plan, also when the envelope hasn't
changed. A small model with stand-in resources confirmed that on Terraform 1.16.2.
So the check stops two mistakes before anything changes:

- **Publishing schema 2 too early,** while `application_image` is still an image
  that the operator hasn't confirmed.
- **Going back to a 2.x image** while the supplied envelope is still schema 2.

The check also refuses a newer image that the operator hasn't confirmed yet, so each
new image needs one more value updated. Terraform can't tell these cases apart
reliably, so one message covers them: confirm the image if it reads schema 2, roll
out 3.0.0 or newer on the current envelope before publishing schema 2, and publish
the previous envelope before going back to 2.x.

The check compares inputs and can't look inside an image, so it doesn't stop these cases:

- The operator confirms an image that can't read schema 2.
- One apply changes both the image and the envelope. If the new image then fails,
  ECS goes back to the old one by itself, and that one can't read the new
  document.
- Somebody rolls the service back in ECS, or changes the service or AppConfig in
  any other way outside this Terraform example.
- Somebody plans from a 2.x copy of the example, which doesn't have the check. The
  guide tells operators to use the Terraform files of the release they deploy, so
  it needs a clear exception: a rollback to 2.x is planned from the 3.0.0 copy until
  the previous envelope is published.

For all of these, the AWS guide states the two-apply order and the restore step. The
project owner accepted all four cases on 2026-12-29.

On AWS, a healthy load-balancer target doesn't prove a cutover. The example checks
`/health`, which answers 200 also when the server has rejected its configuration.
[Issue #1946](https://github.com/IABTechLab/trusted-server/issues/1946) moves that
check to `/ready`. It is a separate fix for any rejected configuration, and 3.0.0
doesn't wait for it.

The later release that removes the schema-1 reader removes this check too, because
the versions just before it all read schema 2.

#### Checking a cutover

The operator checks a cutover with what exists already plus one log line:

- `/ready` answers 200. Startup has then read and composed the configuration.
- `ts config diff` shows no change, on the adapters where EdgeZero can read the
  store.
- Startup logs one `info` line with the application schema and the envelope's
  SHA-256, next to the integration registration lines it already logs. It
  contains no store name, key, or configuration value.
- A route that depends on a changed setting answers as expected.

Before deploying 3.0.0, the operator migrates a copy of the source. `ts config
migrate --dry-run` lists every order change and every asset that needs a decision,
and `ts config validate --target
<adapter>` runs the candidate's checks on the migrated copy. Dashboards,
alerts, and mediator settings that match a provider name need the qualified name
from the moment of the push. The operator guide lists them.

#### Rolling back

No binary older than 3.0.0 reads schema 2, so what a rollback needs depends on
whether the first schema-2 push has happened:

- **To 2.x, before that push:** roll back the binary only. The stored entry is
  still schema 1. This holds for browser Prebid too, as long as the configuration
  names a packaged script that the older release can run. A script that needs the
  browser facade doesn't run on a release without it.
- **To 2.x, after that push:** restore the configuration first, while the 3.0.0
  binary is still running. The operator pushes the archived old source with the
  `ts` of the release they are going back to. EdgeZero sees a valid stored
  envelope, shows a diff, asks for consent, and writes schema 1, which the running
  binary also reads. After it has propagated, the operator activates the old
  binary. Rolling back only the binary fails, on every adapter where the two are
  separate.
- **To 3.0.0 or anything newer:** roll back the binary only. It reads schema 2, so
  the configuration stays. There are two exceptions. A reader rejects unknown
  fields, so if the configuration sets a field the older version doesn't know, the
  operator first pushes one without it and waits for it to propagate. And if the
  packaged Prebid script needs a newer facade version than the older release has,
  the operator configures the previous script first. Otherwise the publisher's own
  Prebid runs.
- **On Cloudflare:** rolling back the Worker version restores the code and the
  configuration together.
- **On AWS:** an ECS rollback does not restore AppConfig. Before going back to
  2.x, the operator publishes the previous envelope again, from the 3.0.0 copy of
  the Terraform example, and waits for it. That copy refuses a plan that changes
  only the image. It can't stop a rollback made in ECS. The example already defers
  rollback automation, and this design doesn't add any.

`ts config migrate` edits the source in place, so the runbook starts by saving a
copy of the old file. Changes made after the cutover aren't in that copy, and the
operator re-enters them by hand before a rollback to 2.x.
Identity provider IDs are the same in both schemas, so user IDs saved under
schema 2 stay usable after any rollback.

Apart from the AWS example's plan check, no tooling blocks a rollback that skips
these steps. Fastly's managed rollback checks only that the target version's linked
configuration is readable. The runbook and the changelog say so plainly. A 2.x
binary that meets schema 2 fails startup and answers 503 until the configuration is
restored.

#### Removing the schema-1 reader

A later release drops the schema-1 reader. Its conditions are that at least one
minor release has shipped after 3.0.0, and that its changelog told operators to push
once with the new `ts` before upgrading. An operator who skips that step gets a
startup error that names the fix. Because this release refuses input that the
previous one accepted, it is also a major release. It also removes the
`apsPrebidRenderers` alias described with the browser facade. Under the proposed
rule for older packaged Prebid scripts, it raises the rehost protocol and removes
their page state too. The 3.x changelog then also tells operators to package a new
Prebid script before that upgrade.

## Required Neutral Lifecycle Boundaries

### Request processing and sharing annotations

DataDome currently communicates a concrete request marker to core before
template lookup. Core uses it to bypass a shared template, require an
unconditional complete origin representation for HTML documents by stripping
conditional and range headers, and make synthesized body-carrying HTML private.
It does not select buffered body processing. Replacing it with either a late
cache-only flag or a blanket buffering requirement would change behavior.

Core therefore owns a small monotonic `RequestProcessingRequirements` value
with three independent axes:

- origin freshness and sharing: ordinary, bypass shared template/readthrough,
  or require an unconditional full HTML representation;
- response privacy scope: unchanged, synthesized body-carrying HTML only, or
  every response;
- fixed browser placement requirements, including a request-conditional
  synchronous asset immediately after the unified tag.

These requirements do not choose `Stream` versus `Buffered` routing and cannot
turn a DataDome-suppressed document into a size-limited full-body buffer.

Every hook may only make a requirement more restrictive. The registry combines
requirements before template-cache, origin-readthrough, and origin-selection
decisions, carries the result through HTML processing, and enforces privacy at
the declared response scope. This is a
processing contract, not a general policy, permission, or vendor-state system.

Registry requirements are an additional monotonic veto, never an alternate
cache authorization path. The request-side shared-template/readthrough gate
keeps every check it has today and adds the registry requirement.
`SharedRequestInputs` and the two functions that read it,
`origin_response_is_shareable` and its template counterpart, are the authority
for that list. This document doesn't repeat it, because a copy could miss a
check, such as the resolved request host or a disqualifying `Authorization`
value. The gate governs warm lookup
and is retained for cold-store authorization. On a miss, origin-response
status, headers, and cacheability additionally gate storage; after processing,
the completed transformation, seam, and nonce requirements can veto storage
again. Neither response-derived gate is retroactively applied to a warm lookup.
A registry hook can make
an otherwise shareable request private or origin-bound; it cannot make a
request shareable when any existing cookie or cache gate rejected it.

The verification matrix covers key-cookie, bypass-cookie, malformed, unlisted,
absent, and empty cookie cases plus cookie-independent origins. Integration
requirements may only restrict those existing decisions. DataDome request
filtering and template-cache effects remain Fastly-only where they are
Fastly-only on the baseline; this split does not invent equivalent adapter
behavior.

DataDome sets these requirements inside the request-filter hook at the point
where it already decides client-tag suppression. Its tag-suppression detail
remains opaque integration-owned request/document state. Core sees only the
neutral requirements and an opaque token returned to later hooks; it has no
DataDome type, field, or JSON path.

### Request preparation and response finalization

GPT diagnostics currently has direct preparation calls in all four adapters, in
`IdentityApp`, and in the publisher path, and a direct finalization call in
core. Add neutral typed hooks for those two existing lifecycle points. The
registry owns opaque request-scoped state between them.

The request trace console depends on GPT diagnostics more deeply. It stays in
core, because it is an operator tool that shows facts from every subsystem, but
diagnostics owns its switch and its session. Core gets three neutral inputs in
place of the concrete types:

- **The switch.** `trace_page_enabled` lives in `[integrations.gpt_diagnostics]`
  and requires `enabled = true`. It stays there in both schemas. The definition
  turns it into one boolean that composition passes to the console's
  pre-dispatch hook, which runs before routing. When the integration is absent,
  disabled, or has the switch off, the boolean is false and an authorized
  request under `/_ts/trace` gets a local 404, as today.
- **The session cookie.** The console's enable and end actions set and clear the
  diagnostics session cookie. The definition supplies those two header values.
- **Document activity.** The publisher path records trace evidence for a document
  only when the diagnostics decision for that request is active. The registry
  exposes that as a boolean.

No general tracing framework is added.

Separately, the static catalog exposes reserved-input normalizers for every
compiled definition whether that integration is absent, disabled, or enabled.

Core reads each Cookie field as UTF-8, so a non-ASCII value doesn't
hide the other cookies in its field, and it skips a malformed pair. A
field that is not valid UTF-8 is dropped with a warning that never contains its
value. That drop is a side effect of GPT diagnostics today:
`sanitize_console_cookie` removes such fields on every prepared request, even
when the integration is disabled. Without it, `handle_request_cookies` returns
an error for the whole request.

The split therefore separates the two jobs. Core gains a neutral Cookie
sanitation step that drops and logs non-UTF-8 fields. It replaces the drop at
exactly the places that call `prepare_request` today, before any integration
normalizer, so no route gains or loses it. On those paths one bad
field still never fails the request or discards pairs from another field. Direct
core tests cover this step without a concrete integration.

Two POST endpoints refuse such a field on purpose. `POST /_ts/api/v1/ec` and
`POST /_ts/consent` read the original Cookie fields first and answer 400 when one
isn't UTF-8, because accepting the request would silently lose identity or
consent cookies. Their check stays ahead of the sanitation step, and their
existing tests stay as they are.

After neutral sanitation, the GPT-diagnostics reserved-input normalizer
captures console activation from the exact `ts_console` query and
`__Host-ts-console` cookie names into `ReservedInputState`, removes only those
reserved inputs, and merges retained fields. The integrations composition
boundary runs catalog normalization before EC setup, template-key construction,
origin forwarding, or generic classification. This static normalization
contract is not an enabled runtime capability, so an absent or disabled
GPT-diagnostics block cannot leak reserved inputs upstream. Core never calls
the concrete catalog, and its tests use neutral Cookie fixtures rather than an
integrations-owned wrapper.

Preparation returns the opaque per-integration decision plus its declared
`RequestProcessingRequirements`. The neutral requirements are available before
the existing template-cache/private decision; under ESI, request-private opaque
state is never copied into a shared template. Registry preparation remains at
the integrations-owned wrapper; request extensions make a repeated neutral
preparation a no-op where an adapter boundary can be re-entered. Core invokes
finalization on the existing response path. GPT diagnostics may request the
fixed synchronous post-unified asset phase
and all-response privacy; an active diagnostics request also sets origin
freshness/sharing to bypass both shared templates and origin readthrough before
the early reader-origin decision whenever the decision requires private/no-store,
including activation, cookie clearing, and malformed or duplicate directive
cleanup. The veto is independent of the response privacy axis and retains
#1169's origin-shareability telemetry. Ordinary head
injectors cannot approximate that position. The current auction-correlation decision is deployment-scoped, not
request-activation-scoped, and becomes a neutral enabled-capability query so
SPA and non-navigation auctions retain correlation without a concrete GPT
import.

### Identity facts used by integrations

Core's identity and consent code reads integration types in four places. Each
becomes a neutral value that passes through composition or document state:

- **Consent sync.** The HTML processor sets a Sourcepoint marker when the adapter
  has an identity graph. The registry already knows
  `identity_graph_available`. It exposes that as a neutral document fact, and
  Sourcepoint reads it when it builds its own script. The registry also names
  Sourcepoint itself: `head_inserts` tells the other head injectors to report
  consent only when `integration_enabled("sourcepoint")` is false. That becomes a
  neutral capability, `reports_consent`, which a definition declares and
  Sourcepoint is the first to declare. The registry checks whether any enabled
  definition has it.
- **SharedID storage.** Core derives where Prebid keeps the SharedID (a cookie,
  local storage, or neither) from Prebid's managed User ID settings. That
  derivation moves to the Prebid owner and returns core's existing
  `SharedIdStorage` value. It has three readers: the `sharedid` provider kind,
  core's cookie writeback, and `Settings::prepare_runtime`, which passes the
  cookie name to `validate_sharedid_key_cookie`. The third runs while settings are
  prepared, before composition has a value to give it. So the call moves out of
  `prepare_runtime` and into composition, right after the Prebid owner has
  produced the value. The check itself stays in core. Startup and deploy
  validation both go through composition, so both still run it, with the same
  message.
- **Consent hash format.** Prebid records which consent-hash format its stored
  IDs use. Core's EC engine receives that as a neutral enum and stops reading
  `PrebidIntegrationConfig`. The Prebid owner supplies it only while browser
  Prebid is active, and core uses the default otherwise.
- **Prebid consent cookies.** Auction routing reduces the inbound Cookie header
  with a Prebid-named type. The same reduction becomes a neutral
  consent-cookie value in the provider preparation input.

None of these changes when or whether an identity provider runs, or what it
sends.

## Browser Composition and APS Renderer

`trusted-server-js` builds only the neutral core IIFE and owns the
bootstrap-safe first-impression source entry point declared as a GPT build
input; it does not emit a second standalone bootstrap tag. Before extraction, the
implementation audits every production value import from an integration or the
fixed `creative` prelude into today's `core/`, `shared/`, and `trace/` trees. Each
import is classified rather than copied blindly:

- Stateful facilities use one versioned `TrustedServerBrowserRuntime` facade.
  Browser core owns its API and adoption rules, while bootstrap code that must
  run before the unified bundle may create the backing `window.tsjs` object and
  selected state first. The initial surface
  includes logging, context-provider registration and context collection,
  auction request construction and normalized response parsing, queue
  installation, slot lookup and rendering helpers, an opaque first-impression
  service, DOM insertion-handler registration, renderer
  registration/dispatch/lifecycle operations, and the trace accessors. GPT,
  Prebid, and GPT diagnostics import those today from `trace/runtime`,
  `trace/pending`, and `trace/handoff`. They read or change state on
  `window.tsjs`, such as `traceEvidence` and `traceGpt`. The two checks imported
  from `trace/validation` hold no state, so they follow the next rule.
- Pure stateless helpers may move to an integration-owned shared source module
  and be bundled into the consuming IIFE. They must not close over or initialize
  browser-core state.
- Types are imported from declaration-only entry points. There are no runtime
  relative imports across the two crate source roots.

The first-impression service owns the physical-element/generation claim map and
all transitions. Its facade methods cover element resolution and read-only
ownership/admission lookup;
Trusted Server claim and pre-request release; publisher auction registration,
pending-delivery transition, delivery consumption, and release; GPT request and
render observation; one fallback reservation; retry delay; the lease duration;
and navigation-generation advance with claim retirement. GPT stores a
Trusted-Server targeting snapshot through a claim handle; Prebid presents the
generation token captured when its callback was scheduled, plus an auction
handle when one exists, and asks the service for a restore decision
and snapshot only while the same physical element/generation has a
Trusted-Server claim awaiting render. A by-element-only lookup cannot authorize
a late callback from an older navigation. Neither caller
reads or mutates claim owner, phase, or targeting fields. GPT may retain its
separate navigation scheduler counter, but it advances the service generation
and retires old claims before new-page admissions; a late old-generation
Prebid callback cannot restore targeting or deliver. The service returns
opaque claim/auction handles or admission decisions, not mutable
`FirstImpressionState` or `FirstImpressionSlotClaim` objects. GPT and Prebid
call this one service. The contract retains #1191's
exact-element/generation binding, bounded overlapping publisher auctions,
retained suppression/denial tokens, pending-render diagnostic without a timer
unlock, and one fallback reservation after an abandoned publisher lease.
Behavioral browser tests cover every transition, targeting restoration before
render but not after render, SPA retirement, and a late overlapping callback
after fallback or navigation. No integration duplicates the claim algorithm.

Runtime calls use a stateless accessor mapped by the integration build to the
already-installed namespace. Facade version 1 is exact, not a compatible range.
Each post-core integration IIFE has a generated outer guard that reads the installed
facade's version and ABI hash before executing any module initializer, global
assignment, listener, timer, DOM operation, or inner IIFE body. A mismatch logs
one diagnostic and returns from the outer IIFE, leaving all installed/shim flags
unset and no integration side effects. For Prebid, the packaged script's prelude
runs first, outside this guard. It creates `window.pbjs` if it is missing and puts
the installer at the front of the publisher's queue. The guard runs when the
queue calls the installer, and a mismatch leaves the publisher's own Prebid in
control, like a protocol mismatch does today. Install callbacks and later event
callbacks resolve `getRuntimeV1()` again when they run rather than retaining an
eager imported runtime object. The integration build fails on any undeclared
cross-root value import. This covers current imports such as Permutive context
registration, Prebid auction helpers, Testlight queue installation, GPT slot
resolution, and the shared script/beacon guards; it is not limited to the APS
renderer examples.

A published facade version is immutable. One checked-in, versioned facade IDL
is the authority for every public value-level member and every named type
reachable from its arguments, results, callbacks, or adoption markers. It
generates the TypeScript declaration consumed by both browser crates and the
ABI record set; the implementation typechecks against that declaration, and an
artifact gate enumerates actual public value members so undeclared extras fail,
apart from the `apsPrebidRenderers` alias and the page state for older packaged
Prebid scripts, both described below.
The canonical type grammar admits explicit primitive/literal types, ordered
tuples, arrays, records and objects with UTF-8-sorted field names and explicit
optional/nullable flags, unions sorted by their canonical member encoding,
callback and Promise signatures, named opaque handles, and named live DOM
references such as `HTMLElement`.
Overloads are distinct records with explicit ordinal and parameter order;
aliases expand through the reachable named-type graph with cycle references by
stable name. Unsupported TypeScript constructs fail generation instead of
being stringified ad hoc. Records cover namespace members, the opaque
first-impression operations, and adoption markers; only types unreachable from
the facade may change without a new version. Records use a fixed kind byte plus
the same
`U32_BE(UTF8_LEN) || UTF8` framing for member path and canonical signature, are
sorted by kind and path, and hash as
`SHA-256("ts-browser-runtime-abi-records-v1\0" || U32_BE(count) || records)`.
The `records-v1` suffix versions the manifest encoding independently of the
facade accessor number. A change in any reachable type or value member changes
the record bytes even when JavaScript erases that type at runtime.

Each released numeric accessor has checked-in exact record bytes and a derived
hash under a versioned ABI snapshot directory. A merge-base-aware CI guard
rejects modification or deletion of any snapshot/version entry already marked
published on the target branch; a changed surface must add a new numeric
accessor and new snapshot. Updating an editable hash beside a changed manifest
cannot pass. The build regenerates the current records, compares them byte for
byte with the declared version's snapshot, recomputes the hash instead of
trusting stored text, and embeds the version/hash pair in browser core and every
integration artifact. Runtime rejects a stale same-version/different-hash asset
exactly as it rejects a numeric mismatch.

The pre-core GPT bootstrap is the deliberate exception to the post-core guard: it
cannot read a facade that has not yet been installed. It stamps its neutral
first-impression service with the expected facade version and ABI hash before
installing listeners. Core checks that marker before adoption; on mismatch it does
not create a competing service or reinterpret pre-core claims. It marks the service
unavailable and makes new-core, immediate-GPT, and facade-based Prebid admissions
fail closed with a diagnostic. Bootstrap callbacks or listeners already installed by
the mismatched artifact may continue; this is not a document-wide fail-closed
guarantee. The GPT bootstrap still runs before the unified bundle and creates or
adopts `window.tsjs`. The neutral browser crate owns a bootstrap-safe
first-impression service fragment generated from the same service source and facade
ABI as core. The integration build places that fragment before GPT's listener code
in the existing synchronous bootstrap tag; this is the one declared cross-root build
import, not a runtime import or a second script tag. GPT bootstrap installs the
service once, and its pre-core lifecycle listeners call that service rather than
closing over a separate claim implementation. Core adopts the exact compatible
service instance and `window.tsjs` identity, preserves pre-bundle claims and
listener markers, validates the runtime-facade version, and initializes only missing
registries. An unmarked pre-upgrade bootstrap may already have queued callbacks or
listeners closing over its own claim algorithm. Core therefore preserves the
`window.tsjs` object for unrelated APIs, marks the neutral first-impression service
unavailable, and makes new-core, immediate-GPT, and facade-based Prebid admissions
fail closed instead of attempting to migrate those live closures or install a second
claim engine. A Prebid script from before the facade has its own claim functions and
keeps using them. Already-installed legacy callbacks may still run; this
mixed-artifact document is diagnosed and is not claimed to have safe
first-impression ownership. GPT may intentionally replace legacy
`adInit`/`scheduleInitialAdInit` functions as the facade is installed; object and
first-impression state identity are preserved, not function identity. Immediate GPT
and the packaged Prebid installer likewise adopt the facade and keep listener
installation idempotent. A new Prebid installation marker, next to today's boolean
`__tsjsPrebidShimInstalled`, includes the facade version and ABI hash; an earlier
unversioned or mismatched shim marker is diagnosed and cannot count as a current
installation. Its prior side effects cannot be undone, so the new shim fails closed
without double-installing patches or setting a current marker. Integration bundles
consume the facade through an external runtime shim and type-only browser-core
declarations; their bundler must not inline the stateful registry implementation.
Artifact tests load bootstrap, core, immediate GPT, synchronous GPT diagnostics, the
neutral finalizer, and a packaged Prebid script in production order and prove that
first-impression claims, Permutive context, logging configuration, renderer
registrations, and APS frame supersession use the same shared state.

Creative no longer raises the shared log level unless its `tsdebug` flag is set,
since #1196. The default remains `warn`, and an explicit publisher `warn`
setting is never overwritten; a production-artifact test pins both.
Permutive context has been visible to core collection since #1223, through
storage that the page's scripts share under a `Symbol.for` key. The facade takes
over that storage, and the collected context stays the same. Server-side
`allowed_context_keys` remains only a key allowlist, not a browser consent gate.
This extraction adds no new browser consent check and does not redesign consent
policy. The server-side consent gate for per-bidder data is described with the
context-key contract.

Browser core installs `tsjs.que` in buffering mode and immediately arms one
idempotent microtask failure fallback. Composition appends a marker after the
complete sequence of immediate integration IIFEs in the unified asset. When
reached, that marker says unified evaluation completed, so the earlier microtask
becomes a no-op. Composition emits a dedicated neutral, same-origin external
classic-script finalizer after the unified immediate asset and every fixed
synchronous post-unified asset, including GPT diagnostics when active. It uses
the same trusted tag-attribute and CSP authorization path as the unified asset,
has neither `async` nor `defer`, and is served by the existing static-asset
handler at `/static/tsjs=tsjs-finalizer.min.js?v=<content-hash>` from bytes
embedded by the neutral browser crate. This is a reserved fixed browser asset,
not an integration module ID; stale query hashes follow the existing static
route's non-immutable current-byte behavior. Its exact bytes/hash
enter `BrowserDocumentAssets` and the document fingerprint as a fixed external
asset. The finalizer invokes the same drain when evaluation reaches it, after
Permutive, all other immediate registrations,
and diagnostics setup are complete. It is not concatenated into the unified
bundle. The drain executes opaque callbacks FIFO, including calls forwarded by
Testlight or pushed while draining, isolates a throwing callback so later
entries still run, and only then changes `push` to execute immediately. If an
immediate IIFE throws before the completion marker, the microtask drains after
that classic script unwinds. If unified evaluation succeeds but diagnostics
throws, the later finalizer still runs. If document injection aborts before the
finalizer, the queue remains buffered and fails closed rather than draining
before required synchronous setup.

The unified bundle also loads without the page pipeline, and there no finalizer
follows it. `creative_runtime_script_tag` puts only the unified script into a
creative, Testlight's `default_shim_src` points at the same bundle, and a
publisher can place the URL by hand. Today core drains the queue while it
evaluates, so those pages must not lose their callbacks. The page pipeline is the
only code that emits the finalizer, so it marks its own unified tag with a fixed
`data-ts-finalizer` attribute. The completion marker reads the attribute from
`document.currentScript`. When the attribute is there, the finalizer drains the
queue as described above. When it isn't, the marker drains the queue itself, after
the last immediate integration has registered. A production-artifact test loads the
bundle through each of the three paths with a preloaded callback and expects it to
run exactly once.

Deferring every preloaded callback until synchronous setup finishes is an
explicit milestone-one browser behavior change, not a claim that only
`requestAds()` is delayed. Production artifact tests cover a preloaded call
with GPT diagnostics active, a Testlight-forwarded call, a callback that
enqueues another callback, throwing unified and diagnostics IIFEs, and the
microtask fallback.

`window.tsjs.apsPrebidRenderers` is the registry that the APS renderer code uses
today, and a cached or stale asset built before the split still reads and writes
it. The facade therefore backs that name as an alias over the new renderer
registry. The alias ships with milestone 1. It stays in 3.0.0, because that can be
the first release with the split. Cached pages from 2.x still need it then, and so
do Prebid scripts that an older `ts` packaged. The later major release that drops
the schema-1 reader removes it. The changelog names both.

The alias is not part of facade version 1, because a published version can't
change. Only assets from before the split use it, and those declare no facade
version. So it has no entry in the interface definition or the ABI records, and
the gate that rejects undeclared public members has a named exception for it. A
source guard rejects any use of the name outside the alias itself and its tests.
Removing the alias then changes neither the version nor the hash, and an
integration asset built for version 1 keeps working.

Every integration IIFE declares the facade version it requires. A mismatched
deferred or stale asset fails closed for that integration with a diagnostic
rather than creating a second registry or mutating an incompatible shape. This
is the runtime version-skew contract for static routes that historically serve
current bytes even when a stale `?v=` value is requested.

`trusted-server-integrations-js` builds integration IIFEs. Immediate modules
are concatenated in the ordering contract above. Deferred and standalone
modules remain separate assets but retain their configuration-relative order
and typed identities.

The browser DOM-insertion dispatcher follows the same ordering rule as Rust
hooks. Its current numeric priority and ID-lexical sort are removed. Immediate
IIFEs evaluate in configured concatenation order, so their registration
sequence already is the configured sequence; no separate ordinal mapping or
inline mapping script is emitted. A handler registers under its owning
integration ID and executes by registration sequence, then by that
integration's local registration sequence. Handler IDs remain diagnostic
identities only, and DOM-insertion handlers are immediate-only so an absent
deferred handler cannot observe mutations too late. Built-in guards must have
disjoint parsed URL ownership as specified above; configuration order is not a
repair mechanism for overlapping substring matchers.

The Rust registration does not carry only a string module ID. Core owns an
immutable `CompiledBrowserAsset` containing the typed module ID, embedded bytes,
SHA-256 hash, and load mode. Composition binds configuration-dependent trusted
script-tag attributes separately and produces a `BrowserDocumentAssets` value
containing:

- the exact ordered byte parts and concatenated hash for the unified asset;
- the ordered deferred and permitted standalone assets with their bytes and
  hashes;
- the fixed creative prelude and neutral external queue-finalizer bytes and hash;
- the configured managed-external Prebid bundle tag, including its emitted
  source URL, every effective attribute, and the configured SHA-256 of its remote
  bytes;
- a deterministic document fingerprint covering injected asset IDs, hashes,
  order, attributes, and the exact static or configuration-rendered inline
  bytes.

The document fingerprint has one canonical byte encoding:

```text
bytes(value) = U64_BE(BYTE_LEN(value)) || value
text(value)  = bytes(UTF8(value))
attribute    = text(ASCII_LOWER(name)) || text(value)
attributes   = U32_BE(count) || SORT_BY_NORMALIZED_NAME(attribute records)
external     = U8(kind) || U32_BE(emission_ordinal) || text(asset_id)
             || attributes || U8(0) || raw_sha256_32
inline       = U8(kind) || U32_BE(emission_ordinal) || text(asset_id)
             || attributes || U8(1) || bytes(exact_inline_bytes)
managed_external = U8(6) || U32_BE(emission_ordinal) || text(asset_id)
             || attributes || U8(2) || configured_raw_sha256_32
document_fingerprint = SHA-256(
  UTF8("ts-browser-document-v1\0") || U32_BE(asset_count)
  || external/inline/managed_external records in emission order
)
```

`kind` is `1` for unified, `2` for deferred, `3` for standalone, `4` for
inline, `5` for the neutral external finalizer, and `6` for a managed-external
script whose bytes are fetched rather than embedded; `0` is reserved. Ordinals
are zero-based positions in actual document
emission order; records are never sorted. The trusted attribute-name constructor
accepts ASCII HTML attribute names only. Names are ASCII-lowercased for encoding,
and duplicate normalized names are rejected before hashing except equal
duplicates collapsed as described below. External payloads use the raw
validated 32-byte content hash; inline payloads include the exact bytes. The
managed-external record includes the exact emitted `src`, `defer`, `integrity`,
and any other effective tag attributes in `attributes`. Its SHA-256 is the
configured one, which is required whenever the tag is emitted. Counts
and lengths make empty values and field boundaries unambiguous. The lowercase
hexadecimal representation is display only; composition embeds the raw 32-byte
digest.

Trusted attributes from immediate assets are merged onto the unified script
tag through validated name/value constructors. Invalid names or values and
duplicate names with different values fail release-mode composition; equal
duplicates collapse to one attribute. None of these checks is only a debug
assertion.

Static serving, cache-busting URLs, and immutable-cache validation consume
`BrowserDocumentAssets`; core no longer performs a crate-global
`all_module_ids()` lookup. Its document fingerprint includes only assets that
can affect the composed document and includes GPT bootstrap bytes. Each head
injector whose generated inline output varies with integration configuration
supplies the exact immutable bytes for that output. The verified EdgeZero
envelope hash already covers configuration, so injectors do not invent
additional configuration fingerprints. Request-dependent head variation is
permitted only when its neutral
`RequestProcessingRequirements` bypass shared-template reuse; request data is
never folded into a composition-wide fingerprint.

Publisher template invalidation is broader than the browser document, but it
does not invent another canonical serializer or hash resolved secret values.
The composition digest is:

```text
SHA-256(
  UTF8("ts-composition-v1\0") ||
  HEX_DECODE_32(verified_envelope.sha256) ||
  BrowserDocumentAssets.document_fingerprint_raw_32 ||
  U32_BE(application_schema) ||
  U32_BE(LEN_UTF8(build_id)) || UTF8(build_id)
)
```

The two digests are raw 32-byte values inside this framing; the EdgeZero digest
is decoded from its validated canonical 64-character lowercase hexadecimal
representation. `application_schema` is an unsigned 32-bit integer. `build_id`
is UTF-8 with a four-byte big-endian byte-length prefix. These fixed widths and
the one explicit length prefix make the input unambiguous; implementations do
not hash the displayed formula, hexadecimal text, or delimiter-free strings.

`BlobEnvelope.sha256` is EdgeZero's already-verified canonical hash of stored data
before secret resolution. It covers schema 2 order sidecars, enabled and
disabled source, neutral settings, overlay results, and secret references
without exposing secret values. Raw resolved secrets never enter a template
key. If a future resolved secret changes document bytes rather than only
authorizing an upstream call, its owner must contribute a reviewed non-secret
behavior fingerprint or make the output request-private; it may not hash the
secret itself. Semantically set-valued fields serialize in deterministic order
before EdgeZero hashes them. When `trusted_server_schema` is absent, the
application schema contribution is exactly `1`.

`build_id` is an artifact-specific deterministic digest of build-time inputs.
The first generator landed with #1198 inside `trusted-server-core/build.rs`,
where it emits `TEMPLATE_BUILD_DIGEST`. Extraction moves it into shared build
support and calls it from each output-affecting crate/build context rather than
cloning its rules. Each context emits a labeled component digest from its
authoritative source and environment, and the final adapter supplies a
deployed-artifact ID composed from those component digests:

```text
record(label, value) = U32_BE(UTF8_LEN(label)) || UTF8(label)
                     || U64_BE(BYTE_LEN(value)) || value
component_id = SHA-256("ts-build-component-v1\0" || SORT_BY_LABEL(records))
build_id     = LOWER_HEX(SHA-256(
  "ts-build-v1\0" || SORT_BY_LABEL(component-id records)
))
```

Each component-ID record has a unique stable component label and the raw
32-byte component digest as its value. Traversal deduplicates an identical
label/digest pair reached through two dependencies; a label with differing
digests fails composition.

File labels are normalized workspace-relative UTF-8 paths. The deployed
component set is every runtime workspace crate reachable from the selected
adapter, including that `trusted-server-adapter-*` crate,
`trusted-server-integrations`, `trusted-server-core`,
`trusted-server-openrtb`, and both browser embedding crates where reachable.
External registry/git dependency source is represented by `Cargo.lock`; local
workspace dependency source receives its own component. Each output-affecting
workspace crate's build script invokes the canonical generator in its own build
context and writes a public raw 32-byte component constant plus its stable label
to a generated Rust file in its `OUT_DIR`. It doesn't use `cargo:rustc-env`,
which would also set the value in the environment of that crate's tests.
Core build support emits the root-workspace component. Each runtime workspace
crate exposes a small component-record traversal that includes its own record
and forwards its direct runtime workspace dependencies' records. The adapter
combines those records once after static linking, deduplicates identical
transitive records, and supplies the resulting ID to composition and template
keys. This is a deterministic ID of compiled build-time digests, even though
the final hash is assembled at startup. No adapter build script tries to read a
dependency's `$OUT_DIR` or infer that dependency's Cargo feature environment.
A target-matched `cargo metadata` gate compares the adapter's resolved runtime
workspace dependency graph with the labels actually assembled; a missing,
extra, or conflicting record fails. Adapters do not reuse a core-only constant
as the deployed artifact ID.

Each component inventory covers its Rust source, build script, manifest,
embedded source assets/templates, and every file declared by that build script
as output-affecting. One labeled workspace component covers root `Cargo.toml`,
`Cargo.lock`, `edgezero.toml`, pinned toolchain/version files, and the canonical
`package.json`/`package-lock.json`; those inputs are not copied into every crate
component. The generator and each build script derive hash inputs and matching
`rerun-if-changed`/`rerun-if-env-changed` directives from the same checked-in
inventory helper; adding an output-affecting `rerun-if-changed` input without
hashing it fails a gate, with one named exception. Core's build script also
watches the inputs of the git version: `HEAD`, the current branch's ref, the
tags, and `packed-refs`. They stay watched and are not hashed. The version they
produce reaches only the `x-ts-version` response header, never template bytes,
and hashing them would empty the template cache on every commit.

Each crate's own build context records `TARGET` and its sorted
`CARGO_FEATURE_*` values; no crate infers another crate's effective features.
Compiler and profile settings come from checked-in files, because a build script
can't see all of them. Cargo doesn't tell it about `lto`, `codegen-units`, or
`strip`, for example. So the workspace component also covers `.cargo/config.toml`
and `rust-toolchain.toml`, and the root `Cargo.toml` it already covers holds the
profiles.

The ID deliberately leaves out the compiler's own identity and
`CARGO_ENCODED_RUSTFLAGS`. The release producer passes `--remap-path-prefix` flags
that contain the checkout path, so hashing the flags would give two builds of one
commit different IDs. The cost is that the ID can't tell apart two builds that
differ only in something set outside the repository, such as a `RUSTFLAGS`
environment variable that adds a `--cfg` or a target feature, or a compiler
wrapper. Release builds don't do that. An operator who does must purge the
template cache after deploying such a build.

`node_modules`, `dist`, `target`, every Cargo `$OUT_DIR`, and generated
manifests/digests are excluded. Exact built browser bytes remain covered by
`BrowserDocumentAssets`, so generated artifacts do not enter this source digest
recursively.

The repository has no `.gitattributes` file today. This work adds one that
enforces LF for hashed text and `-text` for binary inputs, and CI rejects CRLF in
the hashed text inventory. Build-ID output is canonical lowercase hexadecimal.
A different target or feature set intentionally produces a different ID, so each
adapter artifact has its own. Any ID change forces a cold template namespace.

The composition digest is computed lazily and memoized so non-document routes
and ineligible template-cache requests pay no repeated full-config hash cost.
Normal request execution never forces it merely for logging. The startup log line
described under the rollout therefore carries the application schema and the
envelope's SHA-256, which are already known, and not this digest. Provider order
is visible in the existing ordered `/auction` field
`ext.orchestrator.provider_details`. The composition digest remains distinct from
the exact
concatenated unified-bundle hash, whose byte-content semantics are unchanged.

Core uses that configuration digest directly as the template fingerprint's
configuration-and-document contribution; it does not append
`BrowserDocumentAssets.document_fingerprint` a second time because the digest
already covers it. This replaces only the old complete-`Settings` plus
global-bundle digest. It fills the `template_fingerprint` field of
`TemplateCacheKey`, and every other field of that type stays an independent key
input, including `request_path`, the path and query as the reader sent them. The
type is the authority for the list. `TEMPLATE_SCHEMA_VERSION` changes only when the
cache-entry serialization or interpretation format changes; transform/output
code changes are already covered by `build_id`. Tests prove neutral settings, non-head integration
rewriter settings, external and inline assets, and cookie policy changes
invalidate templates without exposing raw configuration.

Browser core currently imports APS renderer logic directly. Replace that
reverse dependency with one neutral renderer registration mechanism. A
renderer-type handler owns descriptor validation, render dispatch, any
renderer-specific bounded capability state, and the renderer metadata needed
to construct a Prebid Universal Creative response. Browser core owns only the
type-keyed handler registry and neutral calls into it:

- Core parses the existing renderer envelope far enough to identify its type
  and retain its opaque payload.
- The APS IIFE registers the one APS handler. GPT and Prebid call the neutral
  registry and never import APS source; no APS source or private APS state is
  inlined into core, GPT, or Prebid.
- APS descriptor validity remains the current handler-owned contract: exact
  required keys, successful encoded-payload decoding and parsing, descriptor/
  bid identity equality, and current price constraints. Core does not weaken or
  reproduce those checks.
- Prebid validates a descriptor before bid admission, carries it only until
  Prebid assigns an `adId`, and scrubs the carrier from both the normalized bid
  and metadata. On `bidAccepted`, with the current `bidResponse` fallback, it
  registers a bounded-TTL capability containing the `adId`, ad-unit binding,
  validated descriptor, and `markWinningBidAsUsed` callback. Registration
  failure demotes the bid to the current negative-CPM failure state.
- GPT authenticates the requesting iframe against the expected slot or ad unit
  before it consumes a capability. Consumption is compare-and-consume atomic,
  source-bound, TTL-bounded, and replay-safe. Only the selected renderer handler
  supplies its renderer source, version, URL, payload, and dimensions for the
  Universal Creative response; GPT does not know APS constants.
- Server-originated renderer descriptors use the same registered validation and
  dispatch handler while retaining the current slot-scoped replay protection.
  The Prebid `adId` path and server-bid path remain distinct neutral entry
  points so one cannot consume the other's authority accidentally.
- The direct `/auction` renderer-bid path in browser core also dispatches
  through this registry; it is not a third APS-aware implementation. Its
  neutral handler receives the validated `impid` targeting/slot binding and the
  handler's own validated descriptor, not bid-normalized generic creative
  metadata. The APS handler applies its existing exact descriptor validation
  and owns renderer dimensions, creative ID, source, version, URL, and payload.
  Separately, the generic-`adm` path preserves its current bid/default dimension
  and creative-ID fallback rules. As today, there are three outcomes, and only
  the first one can use `adm`:
  1. The value doesn't have the structure of a renderer descriptor
     (`parseApsRendererDescriptor` rejects it). It is treated as absent, and an
     otherwise valid `adm` follows the generic path.
  2. The structure is right, but full validation fails (`validateApsRenderer`
     rejects it), for example with `aaxResponse: "not-base64"`. The bid is
     suppressed, even if it also has a valid `adm`.
  3. The descriptor is valid, but its handler is missing or rejects the dispatch.
     The bid is suppressed.

  The handler therefore registers both checks, a structural one and the full
  one, and core calls them in that order.
  Provider admission/drop classification remains unchanged and failures expose
  stable neutral reason codes.
  Renderer failure reasons cross the neutral boundary as stable reason codes
  for the GPT bridge without adding an APS enum to core.

An enabled APS integration whose provider can emit APS renderer descriptors
includes its immediate APS browser module. The synchronous unified script
evaluates core, the fixed creative prelude, and all immediate integration IIFEs
before the separate post-synchronous-assets finalizer drains queued auction
calls; no renderer dispatch runs as an IIFE top-level side effect. On successful
evaluation APS registration and GPT-diagnostics setup are therefore complete
before a queued or later page call can render a descriptor; if an earlier IIFE
aborts evaluation, the microtask failure drain observes no APS handler and
renderer-bearing bids fail closed.
APS module activation is explicit in the activation matrix above. APS renderer
registration is an immediate-only capability; composition rejects
a deferred APS renderer. Its current rendering mode continues to be read while
the synchronous unified script tag is executing, and the APS-owned trusted
attribute remains on that tag. A future switch to a standalone or deferred APS
asset requires replacing `document.currentScript` configuration first.

GPT is also immediate. Its current GPT module reads `document.currentScript`
during module evaluation, so `data-ts-gam-attribution` remains on the unified
synchronous tag and an artifact-level test proves the value is available at
evaluation time. Moving source ownership must not silently make GPT deferred or
move that attribute to a later tag.

Renderer failure is scoped to the owning valid renderer-bearing bid or message.
A descriptor that fails full validation, and a missing or rejecting renderer,
suppress that bid with no generic-creative or native-Prebid fallback. Only a
value without a descriptor's structure keeps the ordinary `adm` behavior above.
Unrelated bids and the page continue. A duplicate type fails Rust composition,
while a defensive browser-side duplicate poisons that type rather than using
last-registration-wins. No renderer route, DOM, message, response, or beacon side
effect is newly created before the selected handler accepts the payload. This
rule does not remove the baseline APS supersession bookkeeping or GPT's
fail-closed event propagation, which may occur while deciding whether a payload
is admissible.
Carrier scrubbing, failed admission, bounded capacity and TTL, source binding,
atomic consumption, replay rejection, and `markWinningBidAsUsed` are part of
the compatibility contract rather than APS-private implementation details that
may disappear during extraction.

The serialized descriptor, validation, sandbox flags, message authentication,
timeouts, and render results do not change.

The production `APS_RENDERER_DOCUMENT`, including its inline browser
JavaScript, moves from the APS Rust source into
`trusted-server-integrations-js/lib/src/integrations/aps/renderer-document.html`.
The browser crate exports its immutable bytes and hash; APS Rust serves those
exact bytes with the existing content type, CSP, and other response headers.
The document's nonce binding, sandbox, message authentication, runner load, and
failure tests move with the asset. No production APS renderer program remains
as a Rust string literal.

`gpt_bootstrap.js` moves with GPT into `trusted-server-integrations-js` and is
exported as a hashed integration-owned inline asset. GPT's Rust head injector
consumes that exported asset; core never embeds it directly. Tests resolve the
asset through the owning package instead of a cross-crate relative path. APS
golden renderer fixtures likewise move to an integration-owned shared fixture
location used by both Rust and browser tests.

The move includes a repository-wide inventory of production executable browser
programs assembled by integration Rust, not only files that already end in `.js`.
The current DataDome, Didomi, GPT, Permutive, Prebid, and Sourcepoint config
initializers, the Prebid prelude template, Sourcepoint `_sp_` property trap, and
GPT-diagnostics activation/history bootstrap move with their owners. Sourcepoint
response patches are Rust regex rewriting behavior rather than standalone browser
programs, so that patch logic stays with the Rust Sourcepoint integration while only
executable fragments/assets move. These core programs are neutral and stay in core,
and the source guard lists each one: `build_bids_script`, `build_empty_bids_script`,
`build_seam_script`, `build_ad_slots_script`, `trace_document_context_script`,
`trace_transport_script`, and `build_trace_only_script` in `publisher.rs`, and
`GPC_HONORED_SCRIPT` in `html_processor.rs`.

This split does not introduce a general template language. Integration-owned
program bodies live in `trusted-server-integrations-js`; integration Rust may
serialize safe data and fill a narrowly generated owner-specific renderer that
preserves the baseline escaping model. This permits the existing narrowly
scoped safe substitutions but does not expose generic templating. Static and
configuration-rendered inline bytes and hashes participate in the document
fingerprint. Request-dependent GPT-diagnostics bytes bypass shared-template
reuse and do not enter the composition-wide document fingerprint. Canonical
formatting may change generated bytes during the move, so behavior and reviewed
goldens—not a blanket byte-for-byte promise—are the acceptance contract. A source/artifact
guard fails when a new production executable integration algorithm is
introduced directly in Rust without an explicitly reviewed data-only exception.

### When each browser change takes effect

The sections above describe the final state. The pieces land in separate pull
requests, and a release may be cut between any two, so each step must leave a page
whose parts work together:

| Step                                    | GPT bootstrap on the page                                                  | Core's rule for the bootstrap                              | What drains the queue |
| --------------------------------------- | -------------------------------------------------------------------------- | ---------------------------------------------------------- | --------------------- |
| The facade lands                        | Today's file, with its own claim functions                                 | Adopts it as today, without a marker                       | The completion marker |
| Every adapter uses the composition root | Today's file                                                               | Adopts it as today, without a marker                       | The finalizer         |
| GPT's browser code moves, second change | The shared claim service, stamped with the facade version and the ABI hash | Strict: an unmarked or mismatched bootstrap is not adopted | The finalizer         |

Today the bootstrap and core's own claim module already share one plain object,
`window.tsjs.firstImpression`, and each has its own functions for it. Core's service
keeps its claims in that object with the same shape, so the two still agree. Under
the proposed rule in the next section, it does so after the last step too. The
strict rule must not come earlier: it would reject the
bootstrap that core itself still puts on the page. The rule, the marker, and the
shared service therefore land in one commit. An unmarked bootstrap that appears
after that step comes from an older cached page, and it is handled as described
above.

The finalizer has the same kind of dependency. The page pipeline adds the
`data-ts-finalizer` attribute only in the change that also adds the finalizer tag
after it. Before that, the attribute is absent and the completion marker drains
the queue. The queue and the bootstrap rule don't depend on each other, so they
can take effect at different steps.

Facade version 1 describes the marker and the "service unavailable" result from
the start, although nothing returns that result before the last step. Otherwise
the last step would change a facade version that a release may already have
published.

At every step, the production-artifact tests load the bootstrap, bundles, and tags
that this revision really emits. The tests for the strict rule arrive with the last
step, together with a frozen copy of today's bootstrap as the unmarked case.

### Prebid scripts that an older `ts` packaged

**Proposed on 2026-12-31. The owner hasn't decided this yet.**

The operator hosts the packaged Prebid script, and its URL and hashes are in the
configuration. So a new binary doesn't replace it. After a binary-only upgrade,
pages run the new core with a script that an older `ts` packaged. That script has
its own copies of the first-impression, APS, and trace code, and it shares plain
page state with core and GPT.

The proposed rule is that such a script keeps working from the first release with
the browser facade until the later major release that drops the schema-1 reader.
The facade may ship in a 2.x release, so that can start before 3.0.0:

- **The rehost protocol stays at 1.** It is the only version number that can stop an
  older script from installing.
- **Core and the integrations keep the page state that the script uses**, with
  today's names and shapes, for as long as the server accepts protocol 1:
  - On `window.tsjs`: `version`, `log`, `firstImpression`, `navGeneration`,
    `adSlots`, `divToSlotId`, `gptSlotHandoffs`, `gptDiagnosticsRecorder`,
    `adInitRefreshInProgress`, `prebidRefreshDispatchInProgress`,
    `apsPrebidRenderers`, and `traceEvidence`.
  - The shared keys `Symbol.for('trusted-server.contextProviders')` and
    `Symbol.for('trusted-server.logLevel')`.
  - On `window`: `__tsjs_prebid`, `__tsjs_trace_active`, and
    `__tsjsPrebidShimInstalled`.
  - The document event `ts-sourcepoint-consent-confirmed`, which the Sourcepoint
    integration sends and the script's SharedID refresh waits for.

  The list comes from a search of every source file that the installer imports at
  `b8cf2e5a4`, and it is checked again at the baseline. It is a compatibility
  surface, like the alias above. Names on it that aren't facade members stay out of
  the interface definition and the ABI records. The gate for undeclared members
  names them one by one.

- **The first-impression claims stay in `window.tsjs.firstImpression`**, with the
  same shape and the same transitions, also after GPT's last step. Code that uses
  the facade gets only handles. An older script changes the same object with its own
  copy of the claim functions, as it does today. The strict rule for an unmarked GPT
  bootstrap doesn't apply to it. The server writes the bootstrap into each page, so
  an unmarked one means a stale page. A packaged script may be older than the server
  on purpose.
- **Core keeps every facade version that a packaged script can require.** A later
  release may add version 2, but it doesn't remove version 1 while packaged scripts
  that need it are supported.
- **A newly packaged script needs the facade.** On a server without it, the script's
  guard stops the installer, and the publisher's own Prebid stays in control. So the
  operator configures a new script only once they won't go back to a release without
  the facade. For an upgrade from 2.0.0 that is the first schema-2 push or later. If
  the publisher's Prebid.js changes before then, the operator packages it with the
  older `ts`. Restoring the old configuration also restores the old URL and hashes,
  so the old script stays hosted until then.

This keeps two properties of the rollout: the binary goes first with no change to
the configuration, and before the first schema-2 push a rollback needs only the
binary.

The cost is that the claim rules are frozen. Two copies of them work on one object,
so a change to how a claim moves from one state to the next has to wait for the
later major release, and so does a change to any name on the list.

That release, the one that drops the schema-1 reader, raises the protocol to 2 and
removes this page state. To avoid a gap on that upgrade, a `ts` with the facade
packages scripts whose prelude accepts protocols 1 and 2. The protocol version is
still one number: the page configuration announces it, and the manifest records it,
so both say 1 until that release. Only the prelude's check accepts the next number
too. In return, protocol 2 may remove only what this list names. Any other
incompatible change needs protocol 3. Scripts packaged with the facade don't need
the old page state, so they keep working. An operator who packaged a new script
before that upgrade does nothing more. A script from before the facade accepts only
protocol 1 and turns itself off, and the publisher's own Prebid runs until a new one
is configured. The changelogs of 3.0.0 and of that release say so.

Scripts for this rule come from 2.0.0 or newer. Earlier Prebid bundles have no
rehost protocol, and the upgrade to 2.0.0 already requires a new script.

**The alternative** is to raise the protocol to 2 when the facade lands. Core could
then drop the old page state at once. But every site would lose Trusted Server's
Prebid auctions from the binary deploy until its new script is configured. After
that, a rollback of the binary would need the old URL and hashes as well. That
breaks both properties above, so this design doesn't recommend it.

## Error Handling

Failures occur as early as the available information allows, with policy
defined per capability rather than one blanket rule.

Build-time failures include an invalid static catalog, missing typed browser
modules, JavaScript compilation failures, and missing generated bundles.

CLI validation rejects retired or mixed configuration shapes, unknown
definitions, invalid integration settings, unresolved qualified provider
references, duplicate routes, incompatible capabilities, invalid auction plans,
and unavailable assets. Startup repeats the checks that apply to a stored entry,
under the rules for that entry's own schema, and normally fails on the same
conditions. Checks on the source file itself, such as table order or the names of
environment overlay variables, have no counterpart at startup. A stored entry can
be older than a check, or older than a claim that a newer binary makes. So in these
integration and route cases startup logs the problem and continues:

- **An asset that another enabled integration would remove**, in either schema.
  The asset policy wins, because it runs first and is final.
- **An operator asset path that a newly declared integration-owned route also
  claims**, in either schema. The asset route is kept and the integration route is
  dropped.
- **A path from the operator's configuration at a reserved route**, such as an
  asset path or a Prebid `script_patterns` entry, in either schema. Nothing is
  dropped, and a fixed route still answers first.
- **An unknown integration ID in a schema-1 entry.** It is ignored, as today. In a
  schema-2 entry it fails startup.

No log line in these cases contains a configured path or URL. If a stored entry
fails any other integration or route check that startup runs, startup fails, in
both schemas. That includes two integration routes that collide with each other,
and a route that an integration declares in its own code at a reserved route. A
fixed application route is never dropped. Core settings outside `[integrations]`
that a push rejects and startup only warns about today, such as
`proxy.certificate_check = false`, stay as they are.

Runtime hooks retain their current `Report<TrustedServerError>` context and HTTP
behavior. Request filters and HTML hooks preserve their existing propagation;
provider failures remain materialized provider outcomes; mediator dispatch,
transport, deadline, parse, and non-2xx failures are logged and fall back to local
ranking without a telemetry row; renderer failure follows
the per-bid rule above. Moving a concrete call behind a registry must not change
that hook's policy or introduce a panic.

Core visibility changes are governed by a reviewed allowlist and a public-API
snapshot gate. Helpers move with their integration when possible. The
implementation plan names every module and item widened for Prebid, APS, and
the other integrations, classifies it as a neutral contract or moves it
outward, and fails CI on an unreviewed new export. Auction-engine inputs such as
transport headers and response-admission diagnostics are specified as part of
the neutral OpenRTB contract rather than exposed accidentally one helper at a
time.

Core tests do not add a dev-dependency on `trusted-server-integrations`, which
would form a cycle. Vendor-specific unit tests and fixtures move with their
owner. Core tests use neutral stubs behind `test-utils`; the implementation plan
inventories current vendor-bearing fixtures, registry constructors, and test
call sites and checks that moved tests are still selected by a native or
target-matched gate.

The integrations crate exposes test-only
`routes_with_source_config`/`routes_with_composition_and_services` helpers (or
an equivalent `TestCompositionFactory` under `test-utils`) for adapter route
tests and cross-adapter parity. Core unit tests use only neutral stub
registrations. The #1135 end-to-end case remains in
`trusted-server-integration-tests/tests/parity.rs`; only integration-owned unit
fixtures move outward. This keeps test construction on the production
composition path without creating a core-to-integrations dev-dependency cycle.

Some names remain in core because they are established wire/configuration
contracts rather than implementation ownership. The reviewed retained-name
allowlist includes `creative_opportunities.slot.providers.{aps,prebid}`, the
browser `tsjs.scheduleInitialAdInit` and `trustedServer` namespace, the GAM
`hb_*` handshake and slot fields, `nextjs-static`,
`rsc_flight`, APS/Prebid slot parameter types, and the historical `prebid_eids`
neutral identity module. It also includes the names that the identity contracts
publish: the SharedID sources and cookie names in `ec/sharedid.rs`, the
`__Host-ts-tcf` consent cookie that the Sourcepoint script writes and core
reads, the generated `pull-sync` provider kind, the request headers
`x-ts-prebid-tcf` and `x-ts-prebid-hash` that the browser sends to
`/_ts/api/v1/ec`, the `PrebidTcf` type that parses the first one, and the
`prebid_user_ids_opted_out` consent check. The last group is the page state that
older packaged Prebid scripts use, which "Prebid scripts that an older `ts`
packaged" lists. Their current serialized
forms and CLI editing behavior remain. Conversely,
`TrustedServerError::Prebid`, concrete Prebid request extensions,
the JS-asset-proxy header constant, the `"adserver_mock"` plan literal,
Permutive's context key and field paths, the Prebid rehost protocol version,
DataDome-only staging input, the per-kind identity vendor defaults, and the
concrete core test fixture move outward or become a named
neutral contract. Core's two benches, `html_processor_bench` and
`consent_decode`, are neutral and stay.

This list was read from the code at the baseline, and the code will change before
implementation starts. So the first step is to run the guard over core and
compare what it finds with the list. A mechanical guard scans production Rust/JS
beneath core, excluding tests, fixtures, generated output, and exact allowlisted
paths/tokens. It rejects any additional concrete vendor token unless added with a
wire-compatibility reason; it is not a raw substring ban across the repository.

## Compatibility Contract

The change intentionally does not preserve operator configuration or config
blob shape. It also intentionally changes provider priority from lexical local
provider-ID order to qualified configuration order. It preserves:

- Integration IDs.
- Existing routes and endpoint behavior.
- Existing integration hook behavior in milestone 1, except for the explicitly
  listed shared-browser-state corrections; schema 2 then changes applicable
  hook order to configuration order.
- Auction plan compilation semantics after configuration normalization, except
  for the documented provider-priority source.
- OpenRTB request, response, routing, timeout, notification, and response
  admission behavior.
- Auction price comparison, mediation protocol, renderer descriptors, and
  provider telemetry schema. A failed mediator is logged, falls back to local
  ranking, and leaves no telemetry row, as landed with #1203. Provider response
  order and a locally selected
  equal-price winner may change when configuration order differs from the old
  lexical order.
- Managed Prebid User ID aliases, collision checks, consent gating, opaque
  LiveRamp envelopes, OpenRTB EID production, EC partner ingestion, and admin
  diagnostics.
- Identity providers: provider IDs and the user ID records that carry them, the
  entry fields and vendor defaults, partner and vendor gates, including those
  that apply while a provider is disabled, call timing and budgets, the
  after-response fallback, pull sync, and the vendor requests themselves. Fastly
  and Axum run them; Cloudflare and Spin still refuse a configuration that enables
  one. Milestone 1 also keeps the `[[ec.identity_providers]]` table.
- The Prebid rehost contract: what `ts prebid client` accepts and writes, a bundle
  URL that always comes with its two hashes, an installer that is never served, the
  merged identity setup, and the fallback to the publisher's own Prebid.
- Permutive's per-bidder first-party data, with its allowlist and consent gates.
- Cache privacy, streaming/buffer decisions, origin-representation policy,
  cookie-key and bypass policy, and every
  existing publisher template-key dimension.
- Current CLI ad-template diagnostics and audit/generator recovery behavior.
- The route and behavioral parity of Fastly, Axum, Cloudflare, and Spin,
  including the shared health and failed-startup contract.

The intentional compatibility breaks are:

- Auction providers move from `[auction.providers]` beneath their owning
  integration and references become qualified.
- Identity providers move from `[[ec.identity_providers]]` to
  `[[integrations.<id>.identity.providers]]`, and `kind` is removed. Every
  operator who configured a 2.x identity provider migrates. Each vendor also
  needs a parent table with an explicit `enabled`; until now an entry ran unless
  it said `enabled = false`. The path of the optional `secrets.token` reference
  changes with the entry. The Secret Store key that it names does not.
- External provider labels change at the schema-2 cutover from local values
  such as `pbs-main` to qualified values such as `prebid.pbs-main`; schema 1
  retains the legacy labels for as long as the runtime reads it.
- The fixed legacy `protocol = "openrtb-2.6"` field is removed from operator
  source rather than copied into each integration-owned provider.
- Every retained integration parent requires an explicit `enabled` value,
  including parents whose current schema supplies a default.
- Disabled retained blocks must deserialize against the new structural schema.
  Deploy already rejects unknown fields and wrong types in a disabled integration
  block. Malformed IDs and invalid retained secret references now fail too, even
  though active-only value checks remain deferred. For disabled identity entries
  the type check itself is new in schema 2: `main` stores one with an invalid
  `settings` value, or with an unknown `kind`, without complaint.
- No operator asset or Prebid script pattern may use a fixed route, such as
  `/health`, or a path beneath `/_ts`. Until now only asset paths starting with `//`
  were refused. Validate, diff, and push apply this from milestone 1; a stored
  entry that has one keeps working with a warning.
- An unknown integration ID in a schema-2 blob fails startup. In a schema-1 blob
  it still only logs a warning.
- Integration and provider parents must use ordinary table headers in
  parent-before-descendant order; dotted-key or inline-table parent shorthand
  is rejected.
- APS providers no longer activate without an enabled `[integrations.aps]`
  parent.
- A retained enabled Prebid parent with neither a provider nor browser-activating
  URL becomes a valid staged no-op; the activation matrix and migration tool
  make this explicit rather than inheriting an integration-specific default.
- References to a known disabled integration are pruned as a kill switch:
  bidder routes report `disabled_by_integration` and stay suppressed from
  client-side fallback, while a disabled selected mediator warns and uses local
  ranking instead of the baseline startup error. Absent and unknown targets
  still fail.
- Attribute and script rewriters use schema-2 configuration order instead of
  the complete legacy sequence. The migration tool shows this order. The
  operator asset policy is not part of it: `js_asset_proxy` decides script URLs
  first and finally in both schemas.
- Responses completed before an auction is abandoned are returned in plan order.
  Until now that one list had no defined order.
- Conflicting trusted attributes for the unified script tag fail composition
  instead of warning and keeping the first value; identical duplicates still
  collapse.
- `js_asset_proxy` blocked/enabled policy also governs matching script preloads,
  rather than leaving a preload for a removed or rewritten script. Today it
  handles only `src` on `<script>`. This is an explicit milestone-one correction
  and is covered separately from ordinary non-script `href`/`src` handling.
- Every opaque preloaded browser-queue callback waits until immediate
  registrations and fixed synchronous post-unified setup finish; successful
  evaluation drains in the separate finalizer, an aborted immediate IIFE uses
  the microtask failure fallback, and a missing finalizer remains buffered. Where
  the bundle loads without the page pipeline, the queue drains at the end of the
  bundle instead of during core's evaluation.
- APS renderer and frame state, which core, GPT, and Prebid each keep a private copy
  of today, becomes one shared state behind the runtime facade. This is an explicit
  baseline bug fix, not an invisible "pure move." Shared context and log state
  already work this way since #1223, and the facade only replaces how they are
  stored. `allowed_context_keys` is not represented as consent enforcement, and a
  consent-policy redesign is explicitly out of scope.
- Stored data gains the application schema and explicit order sidecars. The
  rollout decoder, not the steady-state schema, provides temporary old-blob
  compatibility.

No alternate `[integration]`, `[demand]`, or `[adserver]` selector convention
is supported alongside the single `[integrations]` design. There are no aliases
or precedence rules between competing inventories.

Bundle hashes and cache-busting URLs may change because browser sources are
rebuilt in different crates. The server must emit URLs matching the new
embedded hashes; bundle hashes are not a stable public contract.

## Delivery Scope

This is one architecture design but not one undifferentiated refactor. It has
four reviewable workstreams:

1. Neutral Rust capability and lifecycle contracts.
2. Browser-core separation and `trusted-server-integrations-js`.
3. Concrete Rust extraction, including the identity provider kinds, and
   application composition ownership.
4. Ordered configuration, auction-provider naming, and migration of auction
   profiles and identity provider entries.

The implementation plan must give each workstream its own verification
checkpoint and keep behavior-preserving moves separate from intentional config
and ordering changes.

The first merge milestone contains workstreams 1 through 3 and retains the
current operator schema and provider activation semantics through a temporary
normalization adapter. It delivers the crate boundary without an operator
cutover. The second milestone contains workstream 4, introduces stored schema
2 and the rollout decoder, and replaces the temporary source normalizer with
the new source parser.

Work lands as a series of pull requests, and `main` stays releasable after each
one. Every merged step has one working catalog and unchanged behavior, apart
from the listed corrections, so a release may be cut between any two of them. It
just doesn't deliver the new crate boundary until workstreams 1 through 3 all
meet the milestone-1 exit criteria. The implementation plan lists the pull
requests in order.

Milestone 2 ships in the one release described in the rollout. It lands in two
pull requests: first the runtime that reads both schemas, then the new source, the
schema-2 writer, and migration. They are separate for review, and no release has
to come between them.

Intermediate revisions keep exactly one active catalog while moving
integrations incrementally. The catalog may temporarily delegate individual
entries to explicitly allowlisted implementations still in core, and the
browser manifest may temporarily point individual entries at the legacy source
root. Each move removes one transitional entry. There are never two catalogs or
two interpreted provider inventories, and copied-but-unused duplicate source
trees are forbidden. This scope does not include an external plugin ecosystem.

The milestone-one normalizer is a compatibility boundary, not a second
catalog. It accepts only the current operator and stored shape, resolves current
auction profile strings and identity `kind` strings through the new static
definitions, preserves the current fixed
integration-builder order, lexical provider priority, and implicit APS
activation, and emits the one neutral model consumed by composition. Milestone
two atomically replaces that source parser with the new `[integrations]` parser;
it does not accept both operator inventories. Only the read-only stored-blob
decoder continues to accept the complete legacy shape during rollout.

Milestone exit criteria are independent:

- **Milestone 1 — crate boundary:** only the current operator and stored schema
  are accepted; fixed integration-builder order, lexical provider priority,
  implicit APS activation, operator source semantics, cache policy, adapter
  behavior, identity behavior, and the shared failed-startup answers remain
  unchanged, apart from this list:
  - CLI: the EdgeZero typed hook, `config validate --target`, and
    selected-target validation through the shared descriptor.
  - Rejections that move from startup to `config validate`, `diff`, and `push`:
    a selected mediator that is missing or disabled, which today only
    `build_orchestrator_with_plan` catches; and more than 160 distinct Fastly
    backends. These configurations already fail to start. The changelog lists
    them, because a push that used to succeed now fails.
  - Configured paths at reserved routes, as described with the route claims:
    `validate`, `diff`, and `push` reject an asset or a Prebid script pattern at a
    fixed route or anywhere beneath `/_ts`. A stored entry that has one still
    starts, with a warning, and answers requests as it does today.
  - A stored entry with an asset that another integration would remove starts and
    logs the conflict. Today it fails startup. `push` still rejects it.
  - The GDPR exclusions that Cloudflare and Spin start to apply, because they now
    get the identity registry from the shared builder.
  - The browser-state corrections in the compatibility contract, one-time
    artifact/hash invalidation, queue deferral, the script-preload policy, and
    release-mode trusted-attribute validation.

  Script chaining and disjoint parsed DOM
  ownership already landed and apply to schema 1 as well as schema 2; only their
  ordering source changes later. Every live consumer uses the new composition
  root, every concrete source has moved, `trusted-server-identity-providers` no
  longer exists, the public-API snapshot's explicitly classified
  transitional-export set is empty, and the full repository gates pass.

- **Milestone 2, ordered configuration:** the runtime reads schemas 1 and 2 and
  runs a schema-2 blob completely, with qualified identities, order sidecars, and
  plan ordinals on every normal and recovery path. The schema-1 goldens prove that
  nothing changes for an operator who deploys the binary over a stored schema-1
  entry. The new operator source is the only accepted shape and schema 2 the only
  written one. The EdgeZero destination hook has landed, and every row of the
  destination table has a passing test. CLI output, examples, diagnostics,
  scripts, documentation, the changelog, and the runbook are updated together, and
  the full repository gates pass.
- **Later release, cleanup:** the schema-1 reader is removed under the conditions
  in the rollout section.

## Migration Sequence

Implementation uses reviewable commits, but the merged workspace must never
have two active integration or provider inventories. Steps 1 through 6 comprise
milestone 1; each crate/source move is independently testable under the one
transitional catalog.

1. Add neutral capability, processing-requirement, browser-asset, OpenRTB
   profile/exchange, and mediator contracts to core. Extend the `test-utils`
   feature with only neutral stubs required by extracted integration tests.
2. Replace the closed APS and Prebid profile variants and the mediator's legacy
   `AuctionProvider` use while implementations are still in core. Convert the GPT
   diagnostics (including the trace console and `IdentityApp`), DataDome, and
   operator-asset-policy call sites to neutral contracts, add the script capture
   phase and move both Next.js script stages into it, move the non-UTF-8
   Cookie drop into core, and replace the four identity facts listed above. Pass
   the identity vendor defaults into core instead of reading `KIND_DEFAULTS`. In
   browser code, install the shared runtime facade while the integrations still
   live in the neutral package. It adopts today's GPT bootstrap as it is.
3. Create both new crates and update Cargo aliases, native/WASM checks, JS
   discovery/typecheck/lint/format commands, Dependabot inputs, and test package
   selection in the same change. Update compiled documentation snippets and
   crate-path documentation required for that workspace state. Move
   `TrustedServerAppConfig`, integration validation/secret metadata, and the
   composition facade to the integrations crate; rewire every adapter and the
   CLI to that one composition root while retaining the legacy schema through
   the shared converter. Move catalog-dependent loading, inactive integration-
   secret preprocessing, resolved-value validation, mediator lookup, every
   settings reload caller, and configuration-fixture generator behind that
   facade. The switch to the composition root also makes the composed browser
   assets authoritative: pages get the finalizer tag with its attribute, the
   integration bundles leave `trusted-server-js`, and the release producer starts
   to require both browser crates. Identity provider composition lands here too: Fastly and Axum take
   their identity providers from the composition root, provider and per-adapter
   checks join the shared validation, and the CLI's three app-config wrapper
   types are deleted. First add neutral
   `IntegrationRegistry::from_registrations` construction; convert core engine
   tests to neutral registrations and move tests requiring the real catalog to
   integration-owned test support. Create the explicit Rust catalog as the one
   active catalog, initially delegating through a shrinking, reviewed class of
   transitional core exports, and delete core's old `builders()` and concrete
   `with_plan` composition paths. Create the one browser manifest with an
   equally explicit shrinking map to legacy source paths. No production code is
   copied into an unused duplicate tree. The EdgeZero extension and selected-
   target push validation land here so config consumers cannot bypass the new
   root.
4. Move the identity provider kinds first, because they already compile outside
   core. Until then the composition root reaches them through one transitional
   dependency on their old crate. This is one rename-focused change. It moves
   eight vendors into `src/integrations/<id>/` with their default values, adds
   their catalog entries, moves `pull-sync` and the shared code to
   `src/identity/`, deletes `trusted-server-identity-providers`, and updates every
   guard, alias, and workflow that names it. Then move the integrations that are
   still in core one owner at a
   time, DataDome and GPT diagnostics after their lifecycle seams, APS and Prebid
   after the profile seam, and `adserver_mock` after the mediator seam. Add
   `openrtb`. Each move is a rename-focused change that moves its unit
   tests/fixtures, removes its transitional export, runs the public-API guard,
   and proves the moved tests are selected.
5. Move browser integrations one owner at a time with their unit/artifact tests,
   GPT bootstrap, APS renderer document, integration-owned executable inline
   programs, registry inputs, and shared fixtures. Each move removes one legacy
   manifest path and updates its JS gates immediately. Complete the cross-root
   import audit and remove browser-core APS imports. Composed assets are already
   authoritative since step 3, which is also when the queue finalizer starts to
   appear on pages. In GPT's move, replace the bootstrap's claim functions after
   the unchanged file has moved, and switch on the strict adoption rule in the same
   commit. Under schema 1, immediate
   concatenation reproduces the corrected frozen legacy order through the new
   registration-sequence dispatcher; schema 2 later changes only the order
   source. Cross-adapter system tests remain in
   `trusted-server-integration-tests` and gain load-order coverage for the
   bootstrap, core, immediate modules, the finalizer, and the packaged Prebid
   script.
6. Remove the final Rust and browser transitional exports/path mappings, prove
   the public-API snapshot's transitional class is empty, and run the complete
   schema-one differential and repository gates. This is cleanup and
   verification of the composition switch made in step 3, not a second switch.
7. Add ordered in-memory maps, application schema 2 with
   object-shaped storage and explicit order sidecars, strong qualified provider
   IDs, the integration-owned schemas for auction providers and identity entries,
   and the shared schema-one reader. Let the already-composed hook and provider
   pipelines take their order from a schema-2 blob, with qualified external
   labels and plan-order recovery, and keep the frozen legacy order for a
   schema-1 blob. The CLI doesn't change yet. Test fixtures write schema-2 blobs
   through a test-only writer.
8. Add the TOML source pre-pass, make the schema-2 writer the
   CLI's only writer, and add `ts config migrate` and the destination check. Remove
   the legacy source entry point from ordinary config commands; the isolated
   migration parser may read legacy source only to emit a schema-2 candidate.
   This step waits for the EdgeZero destination hook.
9. In the same change, update operator examples, fixtures, migration
   diagnostics, guides, the changelog, and the adapter-specific runbook.
   Repository/CI path updates associated with moved code are already complete from
   steps 3 through 6.
10. Remove the read-only schema-1 blob decoder only in the later release defined
    by the rollout contract.

Script chaining, disjoint DOM ownership, and trusted attribute validation don't
wait for milestone 2. Steps 8 and 9 merge together. The new source must not reach
`main` while CLI consumers or operator guidance still implement the old one.

When files leave core, the Fastly-SDK migration guard is not weakened. Its
integration `include_str!` entries move to an equivalent guard owned by
`trusted-server-integrations`; neutral core entries remain in core. Integration
tests move integration-owned fixtures and helpers outward. Only platform-neutral
stubs become public under `test-utils`; production APIs are not widened merely
to preserve `cfg(test)` imports.

## Testing and Verification

### Discovery and dependency tests

- The static Rust catalog contains exactly the twenty-four expected definitions,
  and every valid `src/integrations/<id>/mod.rs` directory appears exactly once.
  Test registrations don't count. Today `builders()` adds
  `test_support::async_html_finalization` under `test-utils`, which the Cloudflare
  and Spin runtime fixtures use. It moves to the integrations crate's test
  support, outside `src/integrations/`. Under `test-utils`, composition accepts a
  separate list of extra definitions and adds them after the catalog, in the
  order given, so the static catalog itself is the same in every build. A
  production build has no such parameter.
- Exactly eight definitions register an identity provider kind. Each kind equals
  its integration ID and has vendor default values. Composition adds `pull-sync`
  and no other kind outside the catalog.
- In schema 1, `[integrations.<id>]` for `openrtb` and for each of the eight
  identity IDs is still an unknown integration: an error in source, and a
  warning in a stored blob.
- No workspace member, manifest, script, workflow, or live document names
  `trusted-server-identity-providers`. Historical specifications and plans are
  exempt.
- Invalid, missing, or duplicate catalog IDs fail tests or compilation.
- JavaScript-only and Rust-only directories are accepted.
- A typed Rust reference to an absent browser module fails compilation.
- Embedded bundle hashes match built bytes.
- Core has no dependency on either integrations crate.
- `trusted-server-integrations` has no `edgezero-cli` dependency and compiles in
  every native and WASM adapter graph; the `toml_edit` source module is absent
  from WASM graphs and host command dispatch remains in `trusted-server-cli`.
- Browser core imports no integration source.
- Adapters and CLI import no concrete integration module.
- The public-API gate rejects an added/widened/removed symbol absent from the
  reviewed delta manifest and rejects unrelated changes to the grandfathered
  neutral baseline; core tests introduce no dev-dependency cycle.
- A dedicated native test/clippy gate executes the integrations catalog and
  host-only completeness tests; relying on adapter dependency builds is not
  sufficient to run them.

### Configuration and ordering tests

- TOML parent-table order becomes the integration-owned source-model order.
- The `toml_edit` pre-pass and typed `toml`/EdgeZero parser use the same TOML
  language generation and agree on parity fixtures outside `[integrations]`.
- A dependency-graph gate proves the normal, non-dev CLI and `cargo install`
  graphs directly enable `toml/preserve_order` and resolve the direct
  `toml_edit` dependency to the selected TOML-1.1 generation; a production-mode
  non-lexical fixture fails if either condition is removed. Adapter runtime
  graphs consume only explicit stored sidecars and never depend on TOML or JSON
  object iteration order. Storage tests permute JSON object members and prove
  identical runtime order.
- Nested provider declaration order is retained.
- A parent integration or provider table declared after one of its descendants
  fails before typed deserialization.
- Missing `enabled` fails; omitted integration tables remain inactive.
- TOML-to-envelope-to-runtime round trips preserve both order sidecars exactly,
  independent of JSON object-member order.
- Order sidecars reject missing, duplicate, extra, or mismatched map keys.
- Every stored schema-2 integration object emits `enabled`; a missing value is
  rejected, and a disabled block remains disabled after push and reload.
- Schema-1 stored blobs normalize through the transition reader; schema N+1 and
  every other unknown schema value fail before secrets are resolved. A 2.x binary,
  built from its release tag as described with the rollback test, answers 503 to a
  blob with the schema-2 marker instead of misreading it. The marker sits inside the
  envelope's data, and the outer `BlobEnvelope` version stays 1, because EdgeZero
  treats an unknown envelope version as an error.
- The schema-2 corpus has generated leaf/variant coverage. The current parser and
  writer reproduce its frozen bytes from its frozen sources, and the current reader
  decodes them with the same normalized result, apart from documented default changes. A deliberate edit to a
  published corpus file fails the merge-base guard, and a new case passes it. Its minimal,
  explicit-default, disabled, and maximal cases prove absent and
  semantically default-valued leaves under `integrations` stay omitted, later
  defaults apply without a repush, and disabled source-shaped
  blocks decode without synthesizing enabled-only required fields. They also prove
  that `[ec]`, `[auction]`, and the other global sections are stored as today,
  including the fields that are always written. Prebid
  script-pattern fixtures prove exact case/order comparison after route
  normalization, duplicate rejection, and identical CLI/runtime route claims
  after round trip. The reader also decodes the frozen schema-1 corpus.
- The shared schema-one converter preserves omitted integration defaults, retains
  local external IDs, and reproduces globally interleaved lexical provider
  priority before qualification. For an unknown integration ID, the source
  normalizer fails and the stored-blob reader ignores it with one rate-limited
  warning.
- Config-store loading produces the same registry, JavaScript, and provider
  order that the CLI validated.
- Registry metadata and CLI provider diagnostics report configured ordinals;
  lookup-map or alphabetic iteration cannot masquerade as execution order.
- CLI validation compiles and discards the complete secret-independent plan,
  including routes, bidder ownership, mediator capability, and duplicate
  claims, without constructing runtime capabilities from unresolved secret key
  names. Diff/push fail selected-target validation. Validate with no `--target`
  runs target-neutral Trusted Server checks plus unchanged EdgeZero validation;
  each explicit repeatable `--target` is reported and any selected-target
  rejection fails. Argument-parsing tests prove that `--target` can be repeated,
  that it reaches the application hook with EdgeZero's own `--adapter` unset, and
  that `--adapter axum --store-bindings` still runs EdgeZero's bindings-only
  validation. EdgeZero `--strict` retains its existing manifest meaning.
  Every secret-independent runtime rejection has a matching target-neutral
  error or named-target CLI fixture.
- Read-only CLI consumers see the effective overlay through
  `SourceConfigView` without deploy validation; deploy commands use
  `ValidatedSourceConfig` after the overlay. Mutators and generators operate on
  file-only bytes, retain invalid-baseline recovery where currently supported,
  and never persist overlay values. Invalid candidate plus valid baseline
  refuses; two invalid values retain the current non-disclosing warning and
  write escape hatch.
- Validate/diff/push use the EdgeZero typed-config extension, proving the
  pre-pass, command/target validation, and typed serialization consume one exact
  read and one effective typed value even under concurrent source replacement.
  No command creates config or manifest snapshots. Migrate/validate/diff/push
  with `--no-env` skip both overlay and stale-name scanning and report the skip;
  without it, every retired app-prefixed environment path fails.
- An enabled Prebid parent accepts all three of `external_bundle_url`,
  `external_bundle_sha256`, and `external_bundle_sri`, or none of them. Each
  partial set fails with a message that names `ts prebid client`.
  `[integrations.prebid.bundle]` fails with the parent enabled and disabled.
- `ts prebid client` produces the same script and manifest before and after the
  composition switch, from one publisher fixture. Both contain the Git version, so
  the two builds use one version string. It works in an empty directory
  outside a checkout, with no `npm` on the path and no configuration file.
- Disabled integrations may retain structurally valid provider settings, contribute no
  providers or capabilities, and do not reorder enabled neighbors.
- Every definition with disabled placeholders pairs an omitted active-only field
  that passes structural validation with an omitted structural field that fails;
  no test or implementation classifies serde error strings.
- Disabled placeholder values that current examples rely on, including the
  Google Tag Manager placeholder container, deserialize safely and defer their
  active-only format validation until enabled.
- Retained secret references in disabled source still pass EdgeZero name,
  store-reference, collision, and adapter validation; omitted active-only
  references are accepted, and inactive paths are not value-resolved at
  runtime.
- Bidder and mediator references to explicitly disabled known integrations are
  omitted from the compiled plan with one warning, including while the global
  auction is disabled; absent and unknown targets still fail. Pruned routes
  report `disabled_by_integration` and remain suppressed from Prebid client-side
  fallback, while a disabled selected mediator warns and uses local ranking.
- Nested-only, unknown, missing-enabled, descendant-before-parent, and mixed
  old/new configurations fail with actionable messages.
- Qualified provider references resolve correctly and reject missing or
  incompatible targets.
- Local and qualified provider IDs enforce their separate grammars and bounds.
- Multiple provider instances under APS, Prebid, and standard OpenRTB compile
  with stable qualified identities.
- Provider request build, batch index, response, mediator-input, and local
  equal-price tie order follows integration then local-provider declaration order.
- Each request carries the budget computed when it was built, and all requests
  leave in one batch after the last is built. Tests
  cover adapter timeout bucket boundaries even without deadline expiration.
- Transport-failure recovery paths retain plan order and never fall back to
  lexical provider sorting. An abandoned auction returns its completed responses
  in plan order.
- APS, Prebid, and `openrtb` fixtures cover enabled parents, disabled-parent
  retention, missing-enabled rejection, and the nested provider migration.
- Activation-matrix tests cover APS and Prebid with zero and multiple
  providers, server-only Prebid without browser activation, browser-only Prebid,
  standard OpenRTB, the `adserver_mock` mediator, and identity integrations with
  zero, one, and two entries.
- Identity entries: an omitted `id` equals the integration ID, and a written one
  reaches the stored record byte for byte, with no integration prefix. The same
  `id` in two enabled entries fails, also across integrations and when the two
  differ only by surrounding spaces. `kind` is rejected.
  An omitted entry `enabled` runs, unless the parent is disabled.
- Disabling the parent and disabling the entry give the same result as
  `enabled = false` does today. No lookup runs, no partner is generated, and no
  token is resolved, but
  saved IDs are kept behind the same TCF vendor and GDPR checks. The entry's
  sources return to browser ingest where the operator declared a partner, and have
  none otherwise. The stored entry still holds its vendor defaults. Removing the
  integration withholds its saved
  IDs, as removing the entry does today.
- A record written under schema 1 is readable and refreshable under schema 2, and
  the reverse, for a default `id` and a custom one. This is the rollback case.
- Schema-2 storage keeps identity entries in array order with vendor defaults
  filled in. A candidate binary with a changed default endpoint or source does
  not alter a deployed publisher's entries until the next push. A changed default
  TCF vendor ID adds its built-in gate at startup, as today.
- A plan that needs 161 distinct Fastly backends fails `validate --target fastly`,
  diff, and push with the message that Fastly startup gives, and passes for the
  other adapters. One with 160 passes. Renaming a provider changes no backend.
- `ts config migrate --dry-run` preserves comments and permissions, emits
  frozen explicit defaults and environment-variable path mappings, handles
  server-only Prebid and implicit APS, moves identity entries without changing
  their IDs, preserves exact legacy priority when
  provider owners are contiguous, reports every old/new ordinal and reordered
  pair for every affected comparable capability phase, rejects mixed input, and
  never performs a remote write. Tests pin dry-run exit 1 for unaccepted
  provider/hook/browser reordering, unknown legacy integration tables, and
  manual edits; non-interactive refusal without `--accept-reordering`; explicit
  per-ID unknown discard; and interactive confirmation. Goldens cover the
  shipped example, a redacted unknown-table report with a sentinel secret that
  never appears in stdout, stderr, or logs, parent promotion that
  changes hook order without changing provider order, and disabled Prebid with
  a staged URL and active legacy Prebid Server provider.
- Ordering diagnostics cover provider details, ts-debug, telemetry `is_win`,
  mediator `ext.bidder_responses`, and CLI provider listings in
  addition to request build and response order.

### Capability and behavior parity tests

- After every prerequisite is verified at the baseline, a focused differential
  harness records the exact baseline commit and captures actual output goldens
  for a matrix covering all integrations, APS/Prebid/standard providers including
  globally interleaved IDs, the tag for the packaged Prebid script, Permutive
  per-bidder data with and without consent, GPT diagnostics, Next.js/GTM script
  rewriting, RSC streaming, identity providers, the operator asset policy, and
  the #1135 path. It compares hook order, rendered output, module ID lists, head
  inserts, trusted tag attributes, route tables, plan/provider order, mediator
  input order, identity provider order, and relevant CLI views. Rebuilt
  artifact hashes are recorded separately from behavior deltas.
- The static catalog contains all current integration IDs, the eight identity
  integrations, and `openrtb`.
- APS and Prebid register page/browser and auction capabilities without core
  importing their types.
- `adserver_mock` registers and is selected through the mediator capability.
- Permutive registers its per-bidder context key. The existing fragment-parser and
  `bidderconfig` tests give the same output after they move. More tests cover a key
  that the allowlist doesn't name, a request without consent, no consent context at
  all, a disabled Permutive with the key still allowed, and a second definition that
  registers a key, which fails composition. Core's tests use a neutral key.
- Route tables and duplicate detection retain behavior.
- Common and target-specific reserved-route claims are inserted before
  integration claims. A configured path, tested once as an asset path and once as a
  Prebid script pattern, fails source validation, diff, and push for every affected
  adapter when it collides with discovery, admin,
  auction, page-bids, `POST /verify-signature`, first-party, dynamic TSJS,
  `/health`, `/ready`, or an adapter-only route, or lies anywhere
  beneath `/_ts` or the denied legacy `/admin/keys`, including a path that no
  adapter serves. A stored entry with the same path starts on every adapter, in
  schema 1 and, for a fixed route added later, in schema 2. It logs a warning
  without the path, and each request gets the answer that the baseline harness
  captured: the fixed route's where there is one, and the asset's or the
  pattern's at an unused `/_ts/` path. A route that a definition declares in code
  and that collides with a reserved route fails composition, and a test composes
  the full catalog for every target. A route-manifest parity
  gate proves actual fixed registrations and reserved claims have the same
  method, canonical pattern, precedence, and fallthrough behavior, including
  prefix-dispatched TSJS and root/catch-all behavior. It covers all nine
  `/_ts/api/v1/ec` methods on every adapter, key rotation and deactivation,
  the `/_ts/consent` match inside the Cloudflare and Spin fallback handlers, and
  Fastly's operator asset routes between the integration routes and the publisher
  fallback. All seven methods that can reach publisher fallback
  at the authenticated cache-purge path remain intercepted. Adapters without a
  record store still answer identify and batch-sync with 501. The asset-wins
  route exception is tested only against a newly added integration route.
- A schema-1 and a schema-2 blob accepted by catalog N are exercised under
  candidate N+1 after N+1 widens both a script-source claim and a native route into conflicts. The
  runtime remains available, enforces the exact operator asset policy, drops
  only the colliding integration-owned route, and emits sampled diagnostics
  identifying source fields or asset indexes, participating integration IDs,
  element kind, transition and final actions, and build ID without raw URLs or
  configured route paths. `ts config validate --target` from candidate N+1 reports
  the same conflict on the source file before anyone deploys. For an old source,
  `ts config migrate --dry-run` reports the conflict and exits 1, although the
  migrated copy then validates.
- Conflict-diagnostic sentinel tests put credentials in original and replacement
  URL userinfo, paths, and query strings, and in colliding configured route paths.
  CLI validate/diff/push errors and runtime structured
  logs expose none of those values in stdout, stderr, or logs. Exact matching
  and rewrite outcomes remain unchanged.
- Operator asset policy tests cover both script sources and preloads. An enabled
  asset ends at its exact first-party path and a blocked asset is removed, with
  `js_asset_proxy` declared first, last, and in the middle, and with another
  integration that would replace or remove the same URL. No later rewriter sees
  the element. Ordinary chains still stop at `Remove`. A disabled asset registers
  no proxy route, imposes no outcome, and does not prevent another rewriter from
  changing the element. A second definition that registers an asset policy fails
  composition.
- The overlap check rejects an enabled asset whose origin URL another enabled
  integration would remove, using Prebid's `script_patterns` as the real case. It
  fails validate, diff, and push. Startup logs it and continues, for a schema-1 and
  for a schema-2 entry.
- DataDome preserves unconditional HTML origin-representation handling without
  selecting buffering, and scopes privacy to body-carrying synthesized HTML.
- GPT diagnostics preparation, bootstrap injection, finalization, and caching
  remain unchanged on every adapter path.
- With Next.js and Google Tag Manager enabled together, an exact RSC golden
  proves that a GTM URL inside captured Flight data becomes the first-party path
  with a recalculated record length, that a URL outside the payload is rewritten
  too, and that streaming completes with the
  expected successful response. The existing
  `mixed_flight_first_party_urls_preserve_t_lengths` and
  `mixed_flight_batch_rewrites_every_payload` tests move unchanged. The whole
  Next.js suite runs twice, with GTM declared before and after Next.js, and
  expects identical bytes. A payload over the size limit comes out unchanged in
  both orders.
- GPT-diagnostics reserved query/cookie normalization runs and remains
  idempotent when the integration is absent, disabled, or enabled. All four
  adapters cover multiple Cookie fields, non-ASCII UTF-8 values, which survive,
  and fields that are not UTF-8, which core drops with one warning and no value
  in the log. `POST /_ts/api/v1/ec` and `POST /_ts/consent` still answer 400 for
  such a field. Activation-dependent preparation/finalization stays gated,
  while auction correlation uses deployment capability rather than request
  activation.
- APS and Prebid request construction, transport, parsing, response admission,
  and auction results remain equivalent to current `origin/main` behavior
  except for the documented provider-priority, external-identity, and shared
  browser-state corrections.
- Prepared response parsers consume profile-owned request state without `Any`,
  downcasts, vendor enums, or cross-provider state reuse.
- Prepared outcomes cover both a bound exchange and no-impressions `Skip`, and
  renderer descriptor JSON plus targeting bid identity remains wire-compatible.
- The complete #1159 matrix crosses zero through two providers and pins
  `Disabled`, `Explicit`, and legacy-inferred stored-request intent; malformed
  envelopes; omitted/empty legacy demand; overrides before usable-impression
  admission; zero-impression no-transport `Skip` with
  `routing.skipped_no_usable_demand`; and parser rejection of bids for
  impressions absent from the sent request.
- Bidder routing, notification suppression, telemetry identity,
  and mediator behavior remain equivalent apart from documented ordering and
  schema-2 qualified-identity changes.
- Active DataDome secrets are presence-checked and resolved through unchanged
  object paths; inactive protection and bypass secrets are removed before the
  shared resolver.
- Core-owned preprocessing continues to remove inactive Tinybird token,
  disabled EC-partner pull-token, and disabled schema-1 identity-entry token
  references before the shared resolver. The catalog preprocessor does the same
  for schema-2 identity entries.
- Neutral `ts-eids` ingestion retains managed User ID aliases and collision
  checks, opaque LiveRamp envelopes, consent gating, OpenRTB EID production, EC
  partner ingestion, and admin diagnostics whether or not the `liveramp`
  integration is configured, except for the vendor consent gates that already
  depend on it. Browser ingestion and the server-side `liveramp` provider stay
  separate.
- Identity provider parity tests run the moved kinds' own unit tests and the
  identity conformance launcher unchanged. They prove that the vendor defaults
  passed into core produce the same partner registry, TCF vendor gates, and
  warnings as today, including the gates kept for a vendor the operator did not
  list. They prove that composition builds the same providers, in the same order
  and with the same secrets, as `identity_providers` does today, for both the page
  coordinator and the after-response one. That is the function the Fastly and Axum
  adapters call.
- Cloudflare and Spin still refuse a configuration with an enabled identity
  provider at diff, push, and startup, with the same message, and now also at
  `config validate --target`. A disabled entry stays valid there. Fastly and
  Axum accept both. On Cloudflare and Spin, a source with a built-in GDPR
  exclusion is now withheld where GDPR applies, as on the other two.
- The adapter identity guard still fails when an adapter builds a partner
  registry outside the shared path, after its watched function path changes to
  the integrations crate. A deliberate violation proves it.
- The trace console behaves the same after the neutral inputs replace the
  concrete imports. Tests cover an absent and a disabled GPT-diagnostics block
  and `trace_page_enabled` off, which all give a 404 and record no evidence; the
  switch on, with an active and an inactive document; the exact cookies that
  enable and end set; and the rejection of `trace_page_enabled` without
  `enabled`.
- Core EC tests preserve one request-scoped snapshot across navigation,
  `/auction`, page-bids, publisher work, finalization, and pull sync; at most one
  conditional EID write plus one conflict follow-up; no overwrite of divergent
  state or concurrent withdrawal; idempotent tombstones; snapshot-gated no-op
  pull-read avoidance followed by the required consent reread; grouped
  batch-sync order/accounting; and continued rejection of the removed legacy
  consent-store input.
- Request-processing requirements preserve DataDome origin bypass, full-body
  representation, streaming/buffering selection, scoped private caching, and
  origin-readthrough vetoes, and prevent request-private GPT diagnostics state
  from entering ESI templates. Every GPT-diagnostics decision requiring
  private/no-store independently vetoes shared-template and origin-readthrough
  reuse before origin selection while setting all-response privacy. Tests cover
  active diagnostics, inactive cookie clearing, and malformed/duplicate query
  cleanup, including origin-shareability telemetry under the #1169 readthrough
  path.
- Warm-hit and cold-store matrices combine DataDome/GPT requirements with key,
  bypass, malformed, unlisted, absent, and empty cookies; integration privacy
  can only restrict the existing cookie/cache decision.
- The dedicated mediator capability preserves request construction, ordered
  response input, bounded transport, parsing, and dispatch/transport/deadline/
  parse/non-2xx fallback without exposing the legacy `AuctionProvider` trait. Each
  of those failures falls back to local ranking with no fabricated mediator winner
  and no mediator telemetry row, as `main` does.
- Every adapter answers a failed composition exactly as the table above says,
  whether a loader, target, mediator, route, capability, or identity provider
  stage failed. On Axum this covers failures after its initializer starts. A
  hosting, ingress, or bind failure before that still exits the process with a
  non-zero code. Fastly runs these tests in the default build, where each request
  gets a new sandbox, and with `reusable-sandbox`.
  Tests cover `/health`, `/ready`, a publisher-fallback method, and
  another method, and check that no answer names the failed stage. The existing
  health and startup smoke scripts pass unchanged. Logs distinguish an
  unavailable root or chunk from corruption, and neither is partially decoded.
  Reusable capability objects are immutable and request-stateless, with document
  buffers created per HTML processor.
- The destination check has one test for each row of its table, in the CLI, with a
  fake EdgeZero hook input: every kind of stored entry, with `--local`, with
  `--staging`, and in a dry run. An Axum push without `--local` passes for every
  kind of stored entry, like the one with it. A refused push writes nothing and
  names the flag,
  and `--yes` alone doesn't replace it. The smoke scripts and guides that use
  `config push --local` need no new flag.
- The order for a new Fastly service has its own tests. The first push to an empty
  production store and to an empty staging store is refused without the flag and
  written with it. The deploy's projection then reads the `events` and `telemetry`
  sections of that schema-2 entry, and it reads the same sections of a schema-1
  entry.
- Destination tests with a controlled second read start from schema 2 and change
  the entry to schema 1, to a corrupt value, to a missing key, and to a missing
  store while the prompt is open. Without the flag, each push is refused and the
  changed state stays as it is. With the flag, the push continues to EdgeZero's
  write, which still fails when the store itself is missing on Fastly. One more
  case is a service on an old binary whose store has no entry: its first push is
  refused.
- Upgrade and rollback tests use the Fastly and Axum local stores and real 2.x
  programs. No release so far has binaries to download, 2.0.0 included, and
  by then `main` no longer has the 2.x configuration types. So a CI job checks out
  a 2.x release tag into its own directory and builds that tag's `ts`, Fastly
  adapter, and Axum adapter, with that tag's own toolchain files and `Cargo.lock`.
  A checked-in setting names the tag and its commit: v2.0.0 today, and the latest
  2.x release when 3.0.0 is cut. A
  moved tag fails the job. The job runs until the schema-1 reader is removed, and
  it checks this sequence on both adapters:
  1. The 2.x `ts` pushes the old source. The 2.x binary and the new binary both
     start on it.
  2. The new `ts` pushes the migrated source. The new binary starts on it. The 2.x
     binary answers 503 on `/ready` and 200 on `/health`.
  3. The 2.x `ts` pushes the archived old source over that schema-2 entry. Both
     binaries start again, and a route that depends on the configuration answers
     as in step 1.
- Cloudflare fixtures pass schema-one and schema-two envelopes
  through the manifest-derived property, legacy property, and exact-empty-primary
  fallback without changing the outer binding shape; whitespace-only and
  non-string primary values fail without consulting the legacy property.
- The AWS example's offline checks run against mocked providers. A schema-2
  envelope exported with `--local` is published with its text unchanged when the
  confirmed image equals the application image. The plan fails when the confirmation
  is missing and when it names another image. The second case has the same inputs as
  a rollback that changes only the image. These checks only plan, as they do today.
  A schema-1 envelope passes with no confirmation, on two different images.
- Startup writes the log line with the application schema and the envelope's
  SHA-256 for both schemas, on every adapter, with no store name, key, or
  configuration value in it.
- Interactive migration detects a changed, replaced, or disappeared source
  during a reordering prompt and leaves the operator's newer file untouched;
  the command states the narrow external-editor race after its final comparison.

### Browser tests

- Unified output order is core, creative prelude, and configured immediate
  integrations; fixed synchronous post-unified assets follow, then the neutral
  queue finalizer. Deferred and standalone phases remain separate.
- Immediate and deferred lists preserve configuration-relative order.
- Artifact/import-graph checks reject undeclared cross-root value imports and
  duplicate state-owner signatures. Permutive registration through its IIFE is
  visible to core context collection; Prebid auction helpers and Testlight
  queue behavior still use the single installed runtime.
- Built-in DOM-insertion guards claim disjoint parsed host/path sets with
  exactly one claimant per canonical URL. In milestone 1, composable handlers
  run in immediate IIFE registration order sourced from the corrected frozen
  legacy sequence; in milestone 2, the same dispatcher receives schema-2
  configuration order. Numeric priority and lexical handler ID cannot affect
  either result, query-string substrings cannot steal ownership, and a deferred
  DOM handler fails composition. The build derives the DOM requirement from the
  dedicated registration-accessor import; removing or hiding that import fails
  the artifact check rather than trusting a Rust-authored flag.
- Page-output asset tests pin the exact final URL for `/assets/prebid.min.js` and
  `/assets/testlight.js` as both script sources and script preloads, while
  unrelated element/attribute contexts retain their legacy handling.
- APS is absent from browser core and registers its renderer from its own IIFE.
- Core, GPT, and Prebid artifacts contain no private copy of APS renderer state.
- Existing APS validation, sandbox, messaging, timeout, and rendering tests pass
  through neutral dispatch.
- APS Rust serves the exported integration-owned renderer-document bytes with
  unchanged CSP and response headers; no production APS browser program remains
  embedded as a Rust literal.
- APS remains immediate and reads its rendering mode from the synchronous
  unified tag; a deferred APS renderer is rejected during composition.
- GPT remains immediate and reads `data-ts-gam-attribution` from the unified
  tag through `document.currentScript` at evaluation time.
- Equal duplicate trusted script attributes collapse, while invalid names,
  invalid values, and conflicting duplicates fail release-mode composition
  before HTML is served.
- Missing or rejecting renderers drop only the renderer-bearing bid with no
  fallback or newly created route/DOM/message/response/beacon side effect;
  baseline supersession and fail-closed event handling remain, and duplicate
  registration poisons the type or fails composition.
- Direct-auction tests separately pin generic-`adm` bid/default metadata
  precedence and all three descriptor outcomes, each with a bid that also carries
  a valid `adm`: a value without a descriptor's structure renders the `adm`; a
  descriptor with `aaxResponse: "not-base64"` suppresses the bid; and a valid
  descriptor with a missing or rejecting handler suppresses it too. Valid APS
  descriptors use the handler's exact-key, decoded-payload, equality, and price
  validation and its descriptor-owned dimensions/creative ID even when bid-level
  values differ; valid-descriptor dispatch remains fail-closed.
- Both server-bid and Prebid-`adId` renderer paths cover carrier scrubbing,
  failed admission/registration, bounded TTL and capacity, authenticated source
  and slot binding, atomic consume, replay rejection, renderer-owned Universal
  Creative response metadata, and `markWinningBidAsUsed` preservation.
- Unified, deferred, standalone, and inline assets expose bytes and hashes that
  match the emitted document fingerprint and static responses.
- The neutral finalizer is a synchronous same-origin external classic script
  with its own static response, content hash, fingerprint discriminant, and
  trusted tag attributes. A real-browser test enforces `script-src 'self'` and
  proves the unified asset and finalizer run in order and queued callbacks
  drain. A blocked or missing finalizer leaves the success-path queue buffered.
  Where the unified tag has no `data-ts-finalizer` attribute, as in a creative,
  through Testlight's default shim, or placed by hand, the queue drains once at
  the end of the bundle.
- Independent document-fingerprint vectors cover every asset discriminant,
  emission order, canonical attribute order, empty fields, duplicate normalized
  attributes, exact inline bytes, raw external hashes, a managed-external Prebid
  tag, changes to its URL, SHA-256, SRI, and attributes, and ambiguous-boundary
  inputs; implementations hashing hex text or delimiter-joined fields fail.
- Composition-digest vectors combine the verified EdgeZero data hash,
  document-assets fingerprint, schema, and build ID using the specified raw-byte
  and length framing; reject hex-text or ambiguous concatenation variants;
  change when configured integration/provider order changes; never include
  resolved secret values; and are lazily memoized. A request that doesn't need the
  template cache never computes it. Set-valued source fields serialize
  deterministically.
- Build-ID generator vectors are deterministic across repeated builds and
  independently perturb core, integrations, OpenRTB, selected-adapter Rust,
  browser source, `edgezero.toml`, `Cargo.toml`, `Cargo.lock`,
  `rust-toolchain.toml`, `.cargo/config.toml`, target, and feature inputs; each
  change alters that artifact's lowercase ID while record ordering does not. Two
  builds of one commit in different checkout directories, with the release
  producer's `--remap-path-prefix` flags, give the same ID. A new commit that
  changes no hashed file also gives the same ID, although the git version changes.
  Tests prove every build-script watch input is hashed, except the named git
  version inputs, and every selected workspace dependency contributes exactly one
  component. Exclusion, LF/CRLF rejection, and label/value-width vectors are
  pinned. The adapter traversal is checked against target-matched Cargo metadata,
  deduplicates identical transitive records, and rejects conflicting labels.
- Changing any integration setting that affects generated head output changes
  the document fingerprint; request-dependent head variation bypasses shared
  template reuse through processing requirements.
- GPT bootstrap, APS renderer document, Sourcepoint trap, GPT-diagnostics bootstrap,
  the Prebid prelude template, and the executable inline programs of DataDome,
  Didomi, GPT, Permutive, Prebid, and Sourcepoint resolve from their
  integration-owned package locations and pass reviewed behavior/output goldens.
  Sourcepoint's Rust regex response patches stay with its Rust owner. A guard
  rejects handwritten production integration browser algorithms in Rust string
  literals without introducing a general template framework.
- The three Prebid artifact suites, `prebid-artifact-integration`,
  `prebid-consent-enforcement`, and `prebid-user-id-registry`, keep their cases and
  assertions after the installer, the registry, and the prelude template move. Only
  the paths they read change. They package a
  publisher fixture and cover managed-name alias and collision checks,
  `identityLinkIdSystem` requirements, consent behavior, and a protocol mismatch
  that leaves the publisher's Prebid in control. A request for
  `/static/tsjs=tsjs-prebid.min.js` still answers 404.
- Owner-specific private `$OUT_DIR` directories and manifests reject stale or
  partial output. The two browser build scripts share the existing
  `.tsjs-npm-ci.lock` file lock, so only one of them runs `npm ci` at a time. A
  test starts both at once in a clean checkout and expects one install and two
  complete builds. Other commands, such as Vitest, need no change.
- Clean and incremental Cargo builds prove that changing a sibling integration
  source reruns the integration embed build and changes its manifest/hash while
  leaving an unrelated neutral artifact unchanged.
- Cross-adapter Playwright tests remain in
  `trusted-server-integration-tests` and verify core, creative, APS, GPT, and
  Prebid load order using the moved assets.
- Out-of-Cargo browser harnesses consume the explicit host-exporter manifest
  of Rust-embedded production bytes, verify every hash and load phase, and
  reject stale, mixed-owner, missing, or modification-time-selected artifacts.
- An artifact test loads GPT bootstrap, core, immediate GPT, synchronous GPT
  diagnostics, the neutral finalizer, and a packaged Prebid script in production
  order; proves object and neutral service identity/listener idempotence across
  pre-core bootstrap and adoption, plus the opaque first-impression service's
  claim, targeting snapshot/restore, pending, suppression-token, fallback,
  render, navigation retirement, and lease
  transitions. A stale marked pre-core service fails the adoption check without
  a second service or listener installation; new-code admissions stop, while
  previously installed callbacks are reported as uncontrolled. A separate unmarked legacy
  bootstrap fixture proves new-core/GPT/Prebid admissions stop and the old
  callbacks are reported as uncontrolled, not silently treated as migrated.
  Post-core IIFEs reject
  numeric-version and same-version/ABI-hash mismatches
  without new mutations by the mismatched shim or setting its current-install
  marker. The earlier Rust Prebid config tag may already have created
  `window.pbjs`, and an external older bundle may already have installed a
  shim; neither prior effect can be undone. A stale unversioned or mismatched
  installation marker is diagnosed and cannot satisfy current idempotence or
  cause a double patch. The test also verifies the temporary
  `apsPrebidRenderers` compatibility alias. ABI tests pin the IDL grammar,
  reachable named types, overload ordinals, DOM references, adoption markers,
  and framed record/hash vectors, regenerate each declared surface byte-for-byte,
  reject an undeclared actual value member or modification/deletion of a
  target-branch published snapshot, and permit only a newly numbered snapshot.
  They also prove that the version 1 record bytes are the same with and without the
  alias, and that a new use of its name fails the source guard.
  A second packaged script uses the frozen prelude and installer from the baseline,
  around the same publisher fixture. On the new core it runs an auction and a
  refresh, makes and releases first-impression claims that GPT sees, renders an APS
  bid, and sends Permutive context and trace evidence, all as at the baseline. The
  same test runs again after GPT's last step. In the other direction, a newly
  packaged script on the baseline's core installs nothing, and the publisher's own
  Prebid serves the page. With a page configuration that names protocol 2, the new
  script installs and the frozen one doesn't. A source check compares the page state
  that the frozen installer uses with the spec's list.
  Preloaded and Testlight-forwarded callbacks drain FIFO
  only after diagnostics setup on successful evaluation and observe Permutive
  context. A throwing immediate IIFE triggers the microtask failure fallback; a
  throwing diagnostics IIFE is followed by the external finalizer; missing
  finalizer leaves the queue buffered; and each drain path isolates a throwing
  queued callback.
- Production logging artifacts prove the default remains `warn`, an explicit
  publisher `warn` is not overwritten, and Creative does not raise the shared
  level.
- Sibling-root gates resolve `vitest`, `prebid.js`, and an exported Prebid module
  through the canonical project; the production two-root typecheck passes, an
  isolated failing canary proves source checking is active, and
  Prettier/ESLint use explicit canonical roots.

### Repository gates

Before handoff, run every gate in the numbered list under "CI Gates" in
`AGENTS.md`, as that list stands at the recorded baseline commit. It is the
authority, and this document doesn't repeat it. The split adds only these: the
dedicated native test and clippy gate for `trusted-server-integrations`, the
browser gates for the second source root, the two-root typecheck, the release
fixtures for the second browser crate, and the guards below. The same change adds
them to the numbered list. The explicit package lists in every Fastly
build/check/clippy/test alias include both new Rust crates where applicable.
`clippy-fastly` and `test-fastly` name `trusted-server-identity-providers` today
and name `trusted-server-integrations` instead. The CLI and codegen host lint
gates remain intact, and a dedicated host gate runs catalog completeness and
integration test support. The migrated Fastly-SDK
guard walks the complete moved integration directory and checks the dependency
graph rather than copying the baseline's incomplete handwritten file list.
Each crate/source move updates these selectors in the same change; a coverage
gate proves moved Rust and JavaScript tests were discovered.

The path migration covers repository automation as well as compiled code and
paths assembled dynamically at runtime:
GitHub workflows and PR templates, Dependabot, `AGENTS.md`, `.claude` agents and
commands, the CLI's Prebid packaging command, browser and template-cache smoke scripts,
TypeScript/Vitest/format/lint configuration, crate READMEs, reader-facing docs,
`trusted-server.example.toml`, and documentation-snippet tests. In particular,
the GPT bootstrap fixture path, APS Rust fixture includes, browser integration
build script, and local template-cache harness must resolve the new owners.
VitePress lint/build and `documentation_snippets` remain gates. Historical
archived specs are not rewritten as though they described the new layout.

Several source guards read fixed paths, so a move can turn one off without a
failure. Each of these is updated in the change that moves the code it covers,
and each is shown to fail on a deliberate violation afterwards:

| Guard or input                                 | What the split changes                                                                                                                                                                                                                                        |
| ---------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `scripts/lint-runtime-env.sh`                  | Its source and manifest lists name the identity crate. They name both new Rust crates.                                                                                                                                                                        |
| `scripts/lint-wasm-clock.sh`                   | It covers crates that the Cloudflare Worker links. The integrations crate now links there, so the identity kinds come under this lint for the first time.                                                                                                     |
| `scripts/lint-core-block-on.sh`                | It checks core only. It checks `trusted-server-integrations` too, or code that leaves core would leave the rule.                                                                                                                                              |
| `adapter_identity_guard`                       | It searches adapters for a function path in the identity crate. The path changes with the move.                                                                                                                                                               |
| Fastly-SDK migration guard                     | It lists files by name. It walks the moved directory instead.                                                                                                                                                                                                 |
| `native-container.yml` path filter             | It triggers on the identity crate's directory. It triggers on both new crates.                                                                                                                                                                                |
| CLI domain lint allowlist and its explanations | A comment points to the identity defaults file, and fixtures are listed by path. Both follow the files. It also exempts HTML captures under the fixed path `crates/trusted-server-core/src/integrations/` (`domains.rs`), which becomes the new crate's path. |
| `template_build_digest` test                   | It loads core's `../build.rs` by path, and CI and the AWS example's `test-workflow.mjs` name the test. It follows the generator into shared build support, and both names stay valid.                                                                         |
| `admin_endpoints_match_fastly_router` test     | It searches the Fastly `app.rs` source for `path: "/_ts/admin/`. Once the routes come from typed declarations, that search finds nothing and passes. It reads the declarations instead, and fails if it finds none.                                           |
| Shared JSON fixtures read by core tests        | `aps-renderer-v1.json` and `ec-route-contract.json` are read by path. The APS one moves with its owner, and the core test that needs it moves or gets a neutral fixture. The EC one stays.                                                                    |
| Release producer                               | It verifies one browser crate's bundles. It verifies both from the composition switch on.                                                                                                                                                                     |
| CI Node pin and concurrency guards             | They check every workflow. Jobs added for the new crates follow the same rules.                                                                                                                                                                               |

Linking the identity kinds makes the Cloudflare and Spin artifacts larger, and
those adapters refuse identity providers, so the increase buys their users
nothing. It is the price of one shared composition for every adapter. The review
of this document measured it for Cloudflare, on release builds with symbols
stripped, before `wasm-bindgen` and `wasm-opt`:

| Build               | Raw bytes       | gzip -9 bytes   |
| ------------------- | --------------- | --------------- |
| Baseline            | 11,655,067      | 3,737,485       |
| With identity kinds | 12,640,298      | 4,007,414       |
| Increase            | 985,231 (+8.5%) | 269,929 (+7.2%) |

That measurement also pulled in coordinator construction, so the kinds alone cost
less. Cloudflare limits a Worker to 64 MiB uncompressed and 1 second of startup
time, on both plans, and no longer sets a limit on the compressed size. The Worker
stays far below the first.

The limit is an increase of at most 10% in uncompressed size, for the Cloudflare
and the Spin release artifact. The project owner approved this number on
2026-12-28. It limits what linking the kinds adds and nothing else, so the pull
request that first links them builds each artifact twice, at its own merge base
and at its head, with the same command:

```bash
CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --locked --release \
  --package trusted-server-adapter-cloudflare \
  --target wasm32-unknown-unknown --features cloudflare
CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --locked --release \
  --package trusted-server-adapter-spin \
  --target wasm32-wasip1 --features spin
```

The numbers compared are the sizes of the two `.wasm` files that Cargo writes,
`trusted_server_adapter_cloudflare.wasm` and `trusted_server_adapter_spin.wasm`,
before `wasm-bindgen`, `wasm-opt`, or any packaging. That is the stage of the
table above. The pull
request reports both pairs, together
with Cloudflare's startup time and the growth since the recorded baseline, which
has no limit. Above the limit, it doesn't merge until the linking
decision has been revisited. It must not add a per-adapter vendor list to get under
the limit.

A second guard covers the retired configuration syntax, because the path guard looks
only for moved files. It has two parts. A test in the native gate for
`trusted-server-integrations` runs the new parser on every live fixture and on every
TOML block with an `[integrations]` or `[auction]` table in live documents and
skills. A block that shows an integration table without its explicit `enabled` fails
too, unless it is marked as a fragment. That gate is in `test.yml`, because
documentation-only pull requests skip the integration-test workflow. A text search
in `format.yml` rejects `[auction.providers`, `[[ec.identity_providers]]`,
`profile_config`, and `openrtb-2.6` in every tracked file, inline test sources
included. `docs/superpowers/` is outside it, because documents like this one
describe the old format. Its allowlist names each other exception: the migration
table in the operator guide, the 3.0.0 and older changelog entries, the schema-1
reader and its fixtures, the migration tests, and `scripts/test-runtime-stores.mjs`
and `scripts/test-native-ec-image.mjs`, which build stored schema-1 entries by hand
until the schema-1 reader is removed. Both parts are shown to fail on a deliberate
violation.

A repository path guard rejects active code or tooling that still points to
`trusted-server-identity-providers`, `trusted-server-js/lib/src/integrations`,
or concrete `trusted-server-core/src/integrations/<vendor>` paths, except for an
explicitly allowlisted transitional or historical reference. It checks string
literals and known path joins, not only exact static paths. Dependabot's
existing browser and docs entries remain; this split adds no second browser
entry. The Cargo graph also records the direct `trusted-server-openrtb`
and integration-test dependencies explicitly and removes unused direct browser
crate dependencies from adapters.

## Baseline Defects and Scope Containment

The open-defect and in-flight-work disposition table is the authoritative
inventory of prerequisite fixes, milestone corrections, and coordination-only
work. Every prerequisite fix has now landed on `main`. Before extraction, each
fix's regression test is run again at the recorded baseline commit; a regressed
one gets a separate stacked fix, as described at the top of this document. Move
commits preserve that baseline. A new defect found during extraction also gets
its own fix and test, never a change inside a move. Review findings are not a
reason to add a plugin system, second configuration inventory, or unrelated
public API.

## Risks and Mitigations

### Scope expansion through generic extension points

Moving concrete implementations can invite abstractions for hypothetical
providers.

Mitigation: add only capability contracts exercised by current code. External
providers, non-OpenRTB factories, and additional lifecycle stages remain
separate designs.

### Configuration migration obscures the crate boundary

Combining packaging and configuration work increases the number of affected
files.

Mitigation: keep the behavioral invariant explicit: configuration is
normalized into the same core auction plan and registries. Use focused commits
and parity tests around each boundary.

### Ordering loss across serialization

TOML order can be lost through unordered Rust maps or JSON objects.

Mitigation: use ordered in-memory types, object-shaped stored configuration,
and explicit order sidecars in the hash-verified blob. Enable
`toml/preserve_order`, reject descendant-before-parent source declarations with
the `toml_edit` pre-pass, and test the complete push/store/load path rather than
only the TOML parser.

### Binary and stored-config cutover drift

No binary older than 3.0.0 can read application schema 2, so it fails at startup if
a push or a rollback puts the two together. Because the reader and the writer ship
in one release, no earlier release can read schema 2. After the first schema-2 push,
every rollback to 2.x needs the old configuration restored first.

Mitigation: let the 3.0.0 binary run on the stored schema-1 entry, so that an
operator can prove the binary before they push the new format. Refuse the first
schema-2 push to a store until the operator confirms that every reader is new
enough, and check again right before the write. On AWS, the Terraform example
refuses to plan schema 2 for an image that the operator hasn't confirmed. Document
the order for each adapter, and test the rollback that restores the old
configuration first. What remains is an operator who confirms wrongly or skips the
restore step, the AWS cases that the plan check can't see, and a push from another
machine that lands between the second read and the write. The result is a 503 from
every request until the configuration or the binary is corrected, never a
configuration read wrongly.

### An older packaged Prebid script runs on a newer server

The operator hosts the packaged Prebid script, so it can be older than the server.
If the split changes page state that the script uses, its auctions or its
first-impression claims can go wrong without an error.

Mitigation: keep that page state by name while the server accepts the script's
protocol, test the baseline's script against the new core at each browser step, and
raise the protocol only in the release that removes the state.

### Configuration order silently changes auction priority

Provider order affects request build order, and through it a small part of the
budget, as well as mediator input, response order, and equal price ties. Treating
it as cosmetic would make operator edits surprising.

Mitigation: define configuration order as operational priority, document the
change from the baseline's lexical order, and test each observable consequence.

### Migration detaches saved user IDs

Every saved user ID names the provider that wrote it. If a migrated entry had a
different provider ID, its saved IDs would lose their owner and stop being used,
and nothing would fail visibly. A rollback has the same risk in reverse.

Mitigation: provider IDs are never qualified, the migration never adds or edits
one, and each schema is tested against records written under the other.

### Hidden reverse dependencies

Concrete integrations use core-private helpers and vendor-specific enum arms.
Core also reads concrete integration types from newer code: the identity engine,
auction routing, the HTML processor, and the trace console.

Mitigation: move owned helpers outward, replace vendor matches with the narrow
typed capability and prepared-exchange contracts, and review every new core
public item. Inventory the concrete imports again at the start of extraction,
because `main` keeps adding them.

### A guard that stops matching

Several checks look for a fixed path or function name. After a move they can pass
because they no longer find anything.

Mitigation: update each guard in the change that moves its subject, and prove
with a deliberate violation that it still fails.

### Divergent validation paths

CLI validation and adapter startup could use different catalogs or schemas.

Mitigation: structural read-only commands use `SourceConfigView`; deploy
commands and adapters share the complete secret-independent validation kernel;
only adapter startup continues through resolved-secret construction. No
secondary validation inventory is allowed. Adapters receive the settings,
plan, orchestrator, registry, browser assets, target result, and digest rather
than reconstructing them.

### Stale or incorrectly ordered browser artifacts

Splitting Rust ownership while sharing one Node workspace can embed previous
output, race build scripts, or load APS too late.

Mitigation: write each build directly into a private owner `$OUT_DIR`, share the
existing install lock between both build scripts, configure every sibling-root
resolver/tool explicitly, retain stale-output
refusal, hash built bytes, load core and the creative prelude first, reject
deferred APS composition, and run artifact-level renderer, fingerprint,
version-skew, and ordering tests.

## Acceptance Criteria

The change is complete when:

1. Both new crates are workspace members and statically linked by the CLI and
   every adapter where required.
2. All fifteen current concrete Rust implementation units and all eight identity
   vendors, with their default values, live under
   `trusted-server-integrations/src/integrations/<id>/`. The generated
   `pull-sync` kind lives in the same crate, and the
   `trusted-server-identity-providers` crate no longer exists.
3. The standard provider configuration is supplied by the built-in Rust-only
   `openrtb` integration, making twenty-four static definitions in total.
4. All integration-owned browser sources, assets, unit/artifact fixtures, and
   unit/artifact tests, including production executable inline programs, live
   under `trusted-server-integrations-js`; cross-adapter system tests remain in
   the integration-test crate.
5. Rust definitions, including the identity vendors, use one explicit
   compile-checked catalog with a directory completeness test; browser modules
   remain directory-discovered.
6. Core owns only neutral contracts and execution engines, imports no concrete
   integration or identity provider, and holds no per-vendor identity defaults.
7. One integration can register multiple typed capabilities; APS, Prebid, and
   `adserver_mock` are not special construction paths.
8. `[integrations]` is the only inventory of concrete integrations, auction
   providers, and identity providers. `[[ec.identity_providers]]` and its `kind`
   field are rejected with targeted migration guidance. Every identity provider
   ID is unchanged by the migration, and records written before it stay usable
   after it and after a rollback.
9. Configuration and provider ordering survive config push and runtime loading
   through validated order sidecars and define the documented auction priority.
10. The old `[auction.providers]`, `profile`, `profile_config`, and fixed
    `protocol` fields are rejected with targeted migration guidance.
11. The compiled auction plan retains current-baseline behavior after
    schema-one normalization through an independent flat provider sequence;
    schema 2 makes the explicit change from lexical to configuration-order
    provider priority.
12. Browser core imports no concrete integration, and APS rendering works
    through one immediate registration without private copies in core, GPT, or
    Prebid bundles; the shared-state facade adopts GPT bootstrap state, DOM
    ownership is disjoint, composable handler registration obeys frozen legacy
    order for schema 1 and configuration order for schema 2, and GPT retains its
    synchronous-tag bootstrap contract. Facade versions have immutable
    published IDL-derived ABI snapshots and pre-initializer mismatch guards.
    The first-impression lifecycle remains one opaque core-owned service, and
    queued callbacks drain through a CSP-compatible external finalizer after
    synchronous GPT diagnostics on the success path with separate failure
    fallbacks.
13. `TrustedServerAppConfig`, `SourceConfigView`,
    `PartialSourceConfigView<T>`, `ValidatedSourceConfig`, integration secret
    handling, and final runtime composition are owned by
    `trusted-server-integrations`; core has no concrete config or loader
    dependency, the CLI has no duplicate integration schema, and the host-only
    TOML pre-pass is feature-gated out of WASM graphs. EdgeZero's typed-config
    source/command extension replaces filesystem snapshots and all EdgeZero
    dependencies share its reviewed immutable revision.
14. The CLI source phase and adapter runtime phase use the same catalog-backed
    schemas and pure validation definitions, and all adapters receive one
    post-secret-resolution composition that holds the settings, plan,
    orchestrator, registry, identity providers, browser assets, target, and
    digest. The CLI's three app-config wrapper types are gone. Adapters resolve
    the config location once, and every failed startup follows the shared
    failed-startup table, including `/health` liveness. Fixed application routes
    and the whole `/_ts` namespace are reserved in the shared claim routers: no
    configured path there passes validate, diff, or push, a stored entry that has
    one still starts and is served as it is today, and
    actual adapter router tables are proven complete against those claims.
15. OpenRTB request-local state crosses the transport boundary through a
    prepared exchange-or-skip outcome and bound response parser without `Any`
    or vendor enum variants in core; renderer descriptors retain their wire
    shape through a neutral type.
16. Explicit `enabled`, parent-before-descendant, disabled-retention, activation
    matrix, local-ID, and qualified-ID rules have end-to-end tests, including a
    server-only Prebid migration that does not activate browser behavior and
    known-disabled reference pruning that acts as a kill switch.
17. The release that writes schema 2 also reads schema 1, and its binary starts on a
    schema-1 entry that a 2.x `ts` stored. Schema-1 blobs stay
    readable until the later cleanup release, and schema-2 blobs preserve every
    existing secret path except the identity provider token's, which moves with
    its entry. Every row of the destination check passes its test on both of
    EdgeZero's reads. Pushes that write a local file, which include every Axum
    push, are never gated. A new Fastly service can make its first push before its
    first managed deploy. The rollback to 2.x, with the archived source and with
    `ts` and adapters built from the latest 2.x release tag, passes on the Fastly
    and Axum local stores.
    Cloudflare's outer primary/legacy binding shape is preserved and tested.
18. Browser assets carry bytes and hashes through composition; the versioned,
    unambiguously framed document fingerprint feeds the unambiguously framed
    composition digest and is included once in publisher template fingerprints;
    the artifact-specific build ID covers every reachable runtime workspace
    crate, the selected adapter, OpenRTB, the build-script inputs apart from the
    named git version inputs, the workspace manifest and lock file,
    `edgezero.toml`, the toolchain and Cargo configuration files, the target, and
    the features, and doesn't depend on the checkout path; every existing
    `TemplateCacheKey` field remains; and request-dependent variants bypass
    shared reuse.
19. Core test support, the Fastly-SDK migration guard, Cargo aliases, CI,
    Dependabot, repository automation, browser and cache smoke scripts,
    documentation and snippet tests, and `ts prebid client` cover the new
    crate boundaries, with a stale-path guard and a dedicated native
    integrations-crate gate. Every source guard whose subject moved is shown to
    fail on a deliberate violation after the move.
20. Managed Prebid User IDs keep their current alias, collision, and consent
    behavior, and the Prebid rehost contract stays as it is: the packaging command,
    its manifest and hashes, a bundle URL that always comes with its two hashes, and
    the fallback to the publisher's own Prebid. Permutive's per-bidder data reaches
    the same bidders under the same consent, and core names neither vendor for it.
21. Neutral OpenRTB-EID/EC ingestion, including opaque LiveRamp envelopes,
    partner ingestion, and admin diagnostics, remains in core. The identity
    provider contract, coordinator, budgets, and record rules also stay in core
    and behave as they do today. A disabled identity integration keeps the consent
    checks on the IDs it saved.
22. Both milestone exit criteria and the full repository verification gates
    pass.
23. `ts config migrate --dry-run` produces a schema-2 candidate that passes every
    check except the deploy checks, reports default normalization,
    environment-overlay renames, priority changes across every comparable
    capability phase, unknown legacy tables, and required manual decisions with
    stable exit semantics; discarding unknown
    data requires an explicit per-ID option; interactive writes reject
    intervening local edits, and migration never writes remotely.
24. Reserved GPT-diagnostics inputs and malformed Cookie fields are normalized
    on baseline routes even when diagnostics is absent or disabled, and the two
    POST endpoints that answer 400 for such a field still do.
25. Startup logs the application schema and envelope hash, and the runbook checks
    a cutover with `/ready`, `ts config diff`, that log line, and a response that
    depends on a changed setting. No status endpoint is added.
26. `ts config validate --target` from a candidate release finds every conflict
    that its startup would log or reject on a source in that release's format,
    without
    resolved secrets and without printing configured values. For the 3.0.0 upgrade,
    `ts config migrate` reports the conflicts in the old source, because the
    migrated copy no longer has them. A claim that only the newer binary makes
    never stops it from starting on a stored entry. The changelog and
    the upgrade guide tell operators to run both before they deploy.
27. Both browser build scripts share one install lock and never read each other's
    output; neutral and integration owner manifests hash only their
    artifact-affecting inputs.
28. Before extraction, the review checkpoint is replaced by a recorded
    `origin/main` commit, plus any separate fix for a regressed prerequisite.
    Current-main delta contracts and output goldens are captured, and every
    baseline-dependent inventory is rechecked.
29. Next.js script handling runs in the capture phase before the ordered chain,
    and pages that use Next.js and Google Tag Manager are byte-identical with
    either one declared first.
30. The change that first links the identity kinds makes the Cloudflare and Spin
    release artifacts at most 10% larger, uncompressed, than at its own merge base,
    measured with the commands in "Repository gates".
31. The corpus sources and stored bytes that 3.0.0 ships can't be changed or
    deleted afterwards, and the finished parser and writer reproduce those bytes
    from those sources.
32. No live document, skill, script, fixture, or source file shows the retired
    configuration syntax or an integration without an explicit `enabled`, outside the named
    exceptions, and a guard keeps it that way.
33. The AWS Terraform example fails every plan in which the envelope is schema 2 and
    the application image isn't the one that the operator confirmed. A schema-1
    envelope needs no confirmation.
34. Under the proposed rule for older packaged Prebid scripts, a script that the
    2.0.0 `ts` packaged works on the 3.0.0 server as it did on 2.0.0, with no change
    to the configuration.

## Deferred Work

The following require separate designs and real consumers:

- External vendor-owned crates or adapter-supplied registrations.
- Runtime integration loading or a stable integration SDK.
- Independent integration release and compatibility policies.
- Running identity providers on Cloudflare or Spin.
- New EC, geo, device, and permission-signal provider systems.
- Permission and jurisdiction policy changes.
- Non-OpenRTB auction provider factories.
- Upstream EdgeZero composition and host-service changes beyond the typed-config
  source and command extension and the push destination hook required above.
- Blocking a rollback that skips the configuration restore, beyond the AWS
  example's plan check, and automating the AWS rollback.
- Moving CLI audit detection metadata into integration directories.
