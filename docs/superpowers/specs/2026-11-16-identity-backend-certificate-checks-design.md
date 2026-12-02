# Certificate checks on identity backends

Status: implemented for the current Fastly identity scope; the shipped regression and platform limits are described below.

Issue: [#1556](https://github.com/IABTechLab/trusted-server/issues/1556).
Implementation plan:
[identity backend certificate checks](../plans/2026-11-16-identity-backend-certificate-checks.md).
Origin: PR #1487 review thread `discussion_r4509571994`.
Original program placement on 2026-11-16: wave 2 of #1558, then blocked by
#1507 (cutover PR #1506). The historical program plan records that "#1556 needs only a regression test: #1506 rejects
`proxy.certificate_check = false` and drops the setting from pull sync."

## Problem

`proxy.certificate_check` was meant for local development: setting it to
`false` relaxes TLS certificate verification for the publisher origin. Before
the EdgeZero cutover, Trusted Server registered its own Fastly backends from a
`PlatformBackendSpec`, and four call sites copied the setting into that spec:
asset routes, redirect hops, the publisher origin and EC pull sync
(`ec/pull_sync.rs:237` on main `1810c763a`).

Pull sync is not an origin request. It sends the reader's EC ID with the
partner's bearer token to a third-party partner. When an operator relaxed the
setting for a test origin, pull sync also stopped checking the partner's
certificate. An attacker in the network path could then impersonate the
partner and receive the EC ID and the token. At the reviewed commit, PR #1487
passed the setting into its provider lookup transport too. After review, the
transport was changed to force `certificate_check: true`
(`ec/coordinator/transport.rs:196`), and its constructor no longer takes the
setting. That left pull sync as the only identity backend still following it.

The issue limits "identity backends" to providers and pull sync. On main, the
first-party proxy paths also followed the setting while forwarding `ts-ec` to
third-party targets (`proxy_with_redirects` builds every hop, `proxy.rs:1286`
and `:1347`; `forward_ec_id` defaults to true, `proxy.rs:384`). The same
structural change on #1506 covers them, and the wording change below names
them, but this issue does not add proxy tests.

## Historical cutover source observations

Inspected on 2026-11-16: main `1810c763a` and PR #1506 at
`cc811fc7aa0d234e447a868af5b8ab4ea359326a` (EdgeZero pin `10166628`). These
are source observations.

| Source at #1506 / EdgeZero `10166628`                                         | Fact                                                                                                                                                                                                                                                                                  | Consequence                                                                                                                                       |
| ----------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `core/src/ec/pull_sync.rs` `pull_request`                                     | Builds an `edgezero_core::outbound::OutboundRequest`; reads no TLS setting                                                                                                                                                                                                            | Pull sync can no longer forward the setting                                                                                                       |
| `edgezero-core/src/outbound.rs`                                               | `OutboundRequest` has no certificate or TLS option                                                                                                                                                                                                                                    | The request carries no Trusted Server certificate-verification toggle                                                                             |
| `edgezero-adapter-fastly/src/outbound.rs:659-663`                             | Every TLS backend calls `enable_ssl().check_certificate(host)`, with SNI for hostnames                                                                                                                                                                                                | Fastly always verifies                                                                                                                            |
| `edgezero-adapter-axum/src/outbound.rs:135-146`                               | `reqwest::Client::builder()` with no `danger_accept_invalid_certs`                                                                                                                                                                                                                    | Axum always verifies (reqwest default)                                                                                                            |
| Cloudflare `fetch`, Spin `wasi:http`                                          | No verification knob; Spin maps `TlsCertificateError` to a failure                                                                                                                                                                                                                    | Verification follows platform policy; absence of a request knob does not prove certificate validation                                             |
| `core/src/config.rs` `reject_disabled_certificate_check`                      | `ts config validate` and `push` reject `false`                                                                                                                                                                                                                                        | Operators cannot publish the setting                                                                                                              |
| `core/src/config.rs` `warn_ignored_certificate_check`                         | A live config that still has `false` keeps loading, logs a warning, and keeps `false` in `Settings`                                                                                                                                                                                   | The relaxed value can still reach `dispatch_pull_sync`'s `settings` at runtime                                                                    |
| `git grep certificate_check -- crates/` outside `settings.rs` and `config.rs` | No runtime reader remains                                                                                                                                                                                                                                                             | Production behavior already meets acceptance criterion 1 on #1506                                                                                 |
| Identity conformance PR #1613                                                 | Explicitly excludes post-delivery pull sync ("pull sync's partner writes keep their own tests")                                                                                                                                                                                       | The regression test belongs in pull sync's own tests, not the conformance suite                                                                   |
| PR #1489 (PR B) at `7bb9e741d`, stacked on #1488 then #1487, based on main    | Moves pull sync into `trusted-server-identity-providers/src/pull_sync.rs` (deletes core `ec/pull_sync.rs`). The provider takes an empty `PullSyncSettings {}` and sends through `PlatformLookupTransport::new(services)`, which forces `certificate_check: true` and takes no setting | Criterion 3 holds in #1489's source today. The core test is deleted by #1489, and the durable guard on that stack belongs at the lookup transport |

These observations motivated a regression rather than a transport change. The
current stack includes the pull-sync provider and shared identity application.
The delivered test runs their Fastly post-delivery path; it is not a test of the
removed core `ec/pull_sync.rs` module.

## Acceptance criteria mapping

Issue acceptance and closure are scoped to current Fastly identity traffic.
They do not qualify every platform's certificate policy.

| Issue criterion                                                                  | Current evidence and boundary                                                                                                                                                                                                                                       |
| -------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1. Pull sync and provider backends verify certificates regardless of the setting | The Fastly outbound adapter checks certificates, while the shared outbound request has no certificate toggle. `proxy.certificate_check` cannot relax that path. Other platforms retain their own TLS policy; the configuration guide records the Cloudflare caveat. |
| 2. A relaxed setting never reaches identity backends as a verification override  | `after_response_pull_sync_ignores_relaxed_certificate_check` compares actual recorded requests and persisted partner UIDs for `true` and `false`. The scripted client observes no TLS handshake.                                                                    |
| 3. The pull-sync provider retains setting independence                           | The provider stack is already below this PR's #1613 base. The Fastly regression exercises that provider through the shared after-response coordinator and `OutboundLookupTransport`; no future port to the deleted core module is required.                         |

## Design

### Regression test

The shipped regression is
`after_response_pull_sync_ignores_relaxed_certificate_check` in
`crates/trusted-server-adapter-fastly/src/post_delivery.rs`.

- Arrange two runs differing only in `settings.proxy.certificate_check`: its
  default `true`, and the legacy runtime value `false`.
- Each run builds one shared `IdentityApp`, seeds a private EC row in the named
  Fastly test store, and loads its snapshot through that same app. Finalization,
  after-response coordinator selection, dispatch and readback retain the same
  app. The fixture asserts app identity and removes the private row after each
  run, without touching the row seeded for sibling tests.
- Drive `post_delivery_work` with a `ScriptedHttpClient` and its `TestClock`.
  This executes post-delivery orchestration and the pull-sync provider, but
  bypasses `run_post_delivery` and production `post_delivery_client` construction.
- Require exactly one request per run. Compare method, URI, headers and body;
  compare headers without printing credential-bearing values.
- Assert `identity_after_response_budget_ms`, buffered
  `MAX_PROVIDER_RESPONSE_BYTES`, `ResponseDecoding::Decode`, and
  `OutboundCachePolicy::Bypass` for both requests. Require the partner UID to be
  persisted in both rows, so a skipped or fallback-only run cannot pass.

Run from the repository root with the pinned toolchain:

```bash
cargo test-fastly -- after_response_pull_sync_ignores_relaxed_certificate_check
```

This is a request-behavior regression, not proof of certificate validation.
The current outbound request and recorded request have no TLS field. A future
setting-dependent change to a recorded request field would violate the
comparison, but the test cannot detect a verification change hidden inside the
production network client or platform. A separate real TLS probe would be
needed to qualify that boundary.

### Operator wording

The deployment error, runtime warning, settings doc comment, guides and example
configuration state that `proxy.certificate_check` does not control outbound
certificate verification, including partner and identity requests. The selected
adapter and platform determine verification. Deployment still rejects `false`;
a legacy live config still loads with a warning and keeps its value. Plain-HTTP
local origins remain supported.

The [configuration guide](../../guide/configuration.md) is the canonical operator
explanation of platform limits. Cloudflare same-zone subrequests respect zone
SSL rules, and Full mode does not validate origin certificates. Having no
per-request verification toggle does not establish a universal verification
guarantee. The explicitly Fastly-only provider guidance retains its narrower
certificate-check statement. `CHANGELOG.md` remains historical.

### Alternatives considered

- **Test at the configuration layer only.** `validate_rejects_certificate_check_false`
  and `runtime_ignores_certificate_check_false_with_warning` already exist.
  They prove that the value is rejected or ignored, but not that the ignored
  value has no effect on identity traffic. They are kept, not replaced.
- **Source-scan test that `certificate_check` has no reader outside
  `config.rs`.** It would catch a new reader anywhere, but it breaks on any
  rename or move. The repository's source-scan checks live in CI scripts, not
  in unit tests. Rejected for this XS issue.
- **Narrow the former core pull-sync function's settings argument.** This was
  considered on the original cutover baseline. That function no longer exists
  on the current stack; the provider and shared lookup transport already take
  no certificate-verification setting. No additional production refactor is
  needed for this regression.
- **Remove the field or make it private.** That would change the config
  surface #1506 deliberately kept, so live configs keep loading with a warning.
  Out of scope.
- **Runtime TLS probe (Viceroy or Axum against an origin with a bad
  certificate).** This is the only way to check the adapter's real
  verification. The verification boundary lives in the selected adapter and platform; the
  scripted regression does not exercise it. Recorded as residual risk and a possible
  EdgeZero follow-up. It is not a gate here.

## Preservation obligations

| Scenario                                              | Supported behavior                                                        | Intended change                | Evidence                                                |
| ----------------------------------------------------- | ------------------------------------------------------------------------- | ------------------------------ | ------------------------------------------------------- |
| Default setting (`true`)                              | Fastly pull sync dispatches and persists a partner UID                    | None                           | Differential regression's strict run                    |
| Legacy live setting (`false`)                         | Runtime loading warns and ignores the setting; pull sync still dispatches | Diagnostic wording only        | Runtime config test and relaxed regression run          |
| Deploy validation / config push with `false`          | Rejected                                                                  | Diagnostic wording only        | `validate_rejects_certificate_check_false`              |
| Runtime warning                                       | Identifies the ignored setting and adapter/platform authority             | Remove the blanket TLS promise | `runtime_ignores_certificate_check_false_with_warning`  |
| Origins, assets, redirects and other outbound traffic | Use their adapter/platform transport policy                               | None                           | No production transport or request construction changes |

## Delivery and stacking

- Current base: #1613, `feat/1586-identity-conformance`, carrying the cutover,
  provider stack and shared identity application. The original #1506 base at
  `cc811fc7a` is historical, not a prohibition on today's stack.
- #1613's conformance suite excludes post-delivery work. This independent
  regression covers post-delivery orchestration with an injected client.
- Direct child #1617 and its descendants must retain the same captured-app and
  request contracts when integrating this correction. A known sibling #1622
  also edits `post_delivery.rs`; combined-stack qualification is separate.
- #1556 closure covers current Fastly identity traffic. It does not assert
  deployed TLS qualification or a universal Cloudflare/Spin verification policy.

## Residual risks

- The test does not run production `post_delivery_client` construction or a real
  TLS handshake. Changes hidden inside that client or platform are outside its
  observations, even though post-delivery orchestration itself runs.
- The differential test sees only fields in `RecordedRequest`. If the SDK adds
  a per-request TLS option, the scripted client must record it before this test
  can reject changes to that option.
- Broader platform or deployed certificate qualification requires separate
  evidence. Cloudflare zone SSL policy remains an operator responsibility;
  `proxy.certificate_check` does not strengthen it.
