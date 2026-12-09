# Explicit refusals and optional US policy for all states

## Status and requirements

This design records the policy and configuration implemented for
[#1708](https://github.com/IABTechLab/trusted-server/issues/1708), on top of the
US GPP aggregation in [#1714](https://github.com/IABTechLab/trusted-server/pull/1714).
It accompanies [#1717](https://github.com/IABTechLab/trusted-server/pull/1717).
The new `consent.us_states.all_states` key is a feature under the contribution
guide and requires this reviewed design, alongside the refusal bug fix.

The two requirements are:

1. Respect explicit storage refusals in `NonRegulated` requests, and use
   explicit refusals to withdraw a held EC in `NonRegulated` or `Unknown`.
2. Offer an opt-in US national policy, with a default that preserves existing
   state-list selection.

## Current behavior and problem

The shared consent pipeline extracts request signals, applies the configured
decoding/conflict/expiration rules, and classifies geography. EC creation uses
`allows_ec_creation`; withdrawal uses `has_explicit_ec_withdrawal`.

Before this change, `NonRegulated` allowed creation regardless of an explicit
refusal. `Unknown` blocked creation, but neither it nor `NonRegulated` treated
these refusals as withdrawal. A visitor outside a configured privacy region
could therefore retain an EC after refusing its storage.

US classification previously depended on a resolved region appearing in
`privacy_states`. Publishers also need a deliberate setting that applies the
existing US policy to every US request.

## Shared refusal decision

The private `explicit_refusal` helper returns true for any of:

- Effective decoded TCF Purpose 1 consent is refused, including an effective
  GPP EU TCF section.
- The directly extracted GPC signal is asserted.
- Decoded GPP US aggregation reports an opt-out.
- Decoded US Privacy reports a sale opt-out.

The effective TCF value follows the existing conflict and expiration policy.
An absent or undecodable signal alone does not establish withdrawal. Purpose
4 remains part of the separate EID persistence/disclosure policy; Purpose 1
controls EC storage here.

The policy helpers produce these decisions:

| Jurisdiction   | Input                       | Creation permitted   | Explicit withdrawal            |
| -------------- | --------------------------- | -------------------- | ------------------------------ |
| `NonRegulated` | No explicit refusal         | Yes                  | No                             |
| `NonRegulated` | Any listed explicit refusal | No                   | Yes                            |
| `Unknown`      | No explicit refusal         | No                   | No                             |
| `Unknown`      | Any listed explicit refusal | No                   | Yes                            |
| `Gdpr`         | TCF storage consent/refusal | Existing opt-in rule | Existing explicit-refusal rule |
| `UsState`      | Existing US consent inputs  | Existing US rule     | Existing explicit-opt-out rule |

These are consent-policy decisions. Actual EC creation still requires the
adapter's existing request, generation, storage and response-finalization
conditions.

## Configuration and jurisdiction precedence

```toml
[consent.us_states]
all_states = true
```

`all_states` is a Boolean with default `false`.

Classification follows this order:

1. Missing geography selects `Unknown`.
2. A country in publisher-configured `gdpr.applies_in` selects `Gdpr`, even
   when that country is US and `all_states` is true.
3. For US geography, `all_states = true` selects `UsState` regardless of
   `privacy_states` or whether the region is resolved. The variant carries
   the uppercase supplied region, or `US` when no region is supplied.
4. With `all_states = false`, the existing case-insensitive state-list match
   selects `UsState`; remaining locations select `NonRegulated`.

A US request under the all-states policy needs the signals required by the
existing US creation rule. No signal blocks new EC creation; explicit opt-outs
retain their precedence over permissive signals. The classification itself
does not invent a GPP section or establish GDPR applicability.

The stricter default handling of US geography with an unresolved region is
tracked separately in [#1705](https://github.com/IABTechLab/trusted-server/issues/1705)
and [#1718](https://github.com/IABTechLab/trusted-server/pull/1718). At this PR's
base, an unresolved US region with `all_states = false` remains
`NonRegulated`. When the fallback change is integrated, that case must select
strict US policy independently of this flag; the combined jurisdiction tests
must reflect that distinction. Readable unlisted states still depend on the
flag.

## Consent modes and withdrawal effects

Interpreter mode supplies decoded TCF, GPP and US Privacy decisions. Proxy
mode retains raw strings without decoding them, so the new refusal helper
can act on directly extracted GPC but cannot infer a decoded refusal from a
raw string. The all-states setting changes jurisdiction selection in either
mode; it does not add decoding to proxy mode.

An explicit refusal in the newly covered jurisdictions denies creation.
Existing finalization removes EC response headers and, when an EC cookie was
present, expires that cookie and attempts identity-graph tombstones for the
held IDs. An unknown jurisdiction without a refusal blocks creation while
preserving the held cookie.

The current main-based finalizer expires the cookie before tombstone writes.
An unavailable store or failed tombstone therefore leaves persistence
unconfirmed; failures are logged, and the response's withholding is not proof
of durable revocation. This feature uses that existing failure behavior. The
new refusal regression proves a successful tombstone and cookie expiry.

## Adapter coverage

The policy and configuration live in `trusted-server-core`; adapter code uses
the shared decisions wherever its existing EC lifecycle is wired.

| Adapter    | Applicable behavior and verification boundary                                                                                                                                                            |
| ---------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Fastly     | Existing EC request/finalization paths consume the shared gates; target-matched CI executes the core regressions under Viceroy.                                                                          |
| Axum       | Native core/adapter compilation checks the shared configuration. This main-based branch lacks the later complete EC lifecycle, so the separate RC HTTP experiment is supplementary integration evidence. |
| Cloudflare | Its country-only US projection uses `all_states` when enabled. Shared policy tests establish that decision; this branch does not claim an end-to-end publisher cookie lifecycle.                         |
| Spin       | Existing null geography selects `Unknown`; enabling the flag supplies no new geographic information. Shared explicit-refusal decisions apply where its EC consumers use them.                            |

The setting introduces no header trust or new geo provider. Existing EID and
auction gates continue to consume the EC/consent decisions through their
normal callers.

## Serialization, deployment and rollback

Old `UsStatesConfig` readers reject unknown fields. Serializing the new
default as `all_states: false` would break the documented sequence of pushing
configuration with a newer CLI before upgrading the serving binary.

Serialize the field only when true. An omitted field decodes to false in new
readers; the default payload retains the old nested schema and state list.
An explicitly enabled true value remains serialized and requires a supporting
binary.

For the managed configuration handoff:

1. Default/disabled policy can be published by the new CLI while old binaries
   remain, because serialization omits the false field.
2. Deploy supporting binaries across the serving group before publishing an
   enabled all-states policy.
3. Before rolling back to older binaries, publish configuration with the
   option disabled or omitted through the supporting CLI. Allow the managed
   store's propagation window and verify that the compatible payload is
   available across the serving group before activating the older binaries.

An older tool reading TOML or JSON directly still rejects the new key even
when its literal value is false. Remove the key before passing such raw input
to an older reader. Rollback cannot undo withdrawals already processed or
restore identifiers removed from browser cookies or storage.

## Verification

Required evidence includes:

- Each explicit refusal denies `NonRegulated` creation and requests withdrawal
  in both `NonRegulated` and `Unknown`, with absence controls preserving the
  intended decisions.
- A real decoded TC refusal in an unlisted country reaches the shared policy.
- Finalization of a held live EC after refusal expires its cookie and writes
  a tombstone.
- All-states false/true, listed/unlisted/missing US regions, non-US geography,
  missing geography and publisher-configured GDPR precedence.
- Settings TOML/JSON parsing, actual Settings serialization, false omission,
  a strict legacy US-state schema accepting the default payload, and an
  enabled-true round trip that an old reader rejects.
- Meaningful controls restoring the old refusal behavior, disabling the flag,
  and restoring default-false serialization must fail the relevant tests.
- The current revision's applicable Rust adapter test/lint, JS, formatting and
  other repository CI gates before requesting review.

The source tests and configuration probes establish these contracts without
claiming deployed geo protection, external CMP behavior or universal adapter
runtime certification.

## Review log

- Round 1: an independent review checked policy, defaults, adapters, failure
  behavior and compatibility against the implementation. It identified the
  need to wait for managed configuration propagation before rollback. Added
  that verification step here and in the configuration guide.
- Round 2: a separate independent review checked the revised design against
  the shared policy, adapters, finalizer and managed configuration serializer.
  No blocking findings or optional corrections remained; the propagation-aware
  rollback instructions resolved the first round's gap.
