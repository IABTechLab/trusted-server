# Stable UID lifetime

Follows the
[server-to-server EID collection design](2026-10-30-s2s-eid-collection-design.md)
(sections 8.2 and 10) and the
[identity-only tsjs mode](2026-11-17-identity-only-tsjs-design.md).

## Problem

A publisher that uses Trusted Server for identity only depends on the mirror
cookie to hand stored IDs to its own Prebid. Two limits end an ID after 30
days whatever kind of ID it is:

- validation clamps every expiry a provider states to 30 days
  (`MAX_EXPIRY_SECS` in `ec/coordinator/validate.rs`)
- the mirror caps every UID's `exp` at the start of the UTC day plus 30 days
  (`MIRROR_MAX_EXPIRY_SECS` in `ec/mirror.rs`, WB-4)

That bound suits an ID a vendor rotates or expires. It does not suit an ID
that is the same value for as long as the publisher keeps it: a SharedID, or
a pull-sync partner's ID for the EC. A reader who returns after 31 days has
neither on the page until a navigation rebuilds the mirror, although the EC
row holding them lasts a year.

## Decision

A source can have a UID lifetime of its own, from 1 to 365 days. It replaces
the 30-day bound for that source in the row and on the mirror. Stable sources
get 365 days by default; every other source behaves as today.

| Source                                                   | Lifetime without the setting         |
| -------------------------------------------------------- | ------------------------------------ |
| Claimed by an enabled `sharedid` provider                | 365 days                             |
| Pull-sync partner's source that no enabled provider owns | 365 days                             |
| Any other                                                | None: provider expiry, up to 30 days |

365 is the ceiling because a UID cannot outlive its EC row, which lasts one
year from its last write.

## Design

### Configuration

`[[ec.partners]]` gains one optional key:

```toml
[[ec.partners]]
name = "Example IDs"
source_domain = "ids.example.com"
bidstream_enabled = true
mirror_enabled = true
uid_lifetime_days = 365
```

`uid_lifetime_days` is an integer from 1 through 365 (`UidLifetimeDays`, a
validated newtype). Zero, 366, negative, fractional, boolean
and string values fail configuration parsing. It is omitted from serialized
settings when unset. A value on a stable source overrides the 365-day default,
so `uid_lifetime_days = 30` restores the earlier period.

### Which sources are stable

`PartnerConfig` records `uid_lifetime_days` and a `stable_uids` flag.
`PartnerConfig::uid_lifetime()` returns the configured days, else 365 days for
a stable source, else `None`. A source is stable when:

- `trusted_server_identity_providers::partner_registry` marked it with
  `PartnerRegistry::mark_stable_uids`, which it does for every source of an
  enabled `sharedid` provider, beside the existing GDPR-exclusion marking; or
- its partner has a `pull_sync_url` and no enabled provider owns the source,
  whether or not `pull_sync_enabled` is set, so turning pull sync off keeps
  the lifetime of the UIDs it pulled (#1715). A vendor provider that claims a
  pull-sync partner's source keeps its own expiries.

A disabled `sharedid` provider's source is not stable. Its stored UIDs keep
the `exp` they were written with, and the mirror caps them at 30 days again.

No vendor kind is stable by default. A publisher opts a vendor source in with
the setting.

### Row expiry

`validate` resolves a UID's expiry with the source's lifetime:

| Provider states      | No lifetime (today)       | With a lifetime                |
| -------------------- | ------------------------- | ------------------------------ |
| Nothing              | No `exp`                  | No `exp`                       |
| An exact time        | Earlier of it and 30 days | Earlier of it and the lifetime |
| A period             | The period, up to 30 days | The lifetime                   |
| A zero period        | Dropped as expired        | Dropped as expired             |
| A time not after now | Dropped as expired        | Dropped as expired             |

A period is the kind's own choice of how long to keep an ID (24 hours by
default, 30 days for a SharedID), so the lifetime replaces it. An exact time
comes from the vendor, as a UID2 token's `identity_expires` or a ConnectID
cookie's expiry does, so it still applies when it is earlier. The refresh time
(`from`) keeps its 30-day clamp: a lifetime changes how long an ID is served,
not when its provider is next asked.

A pull-sync UID states no expiry. With #1715 (see [Related work](#related-work))
it is stored with an expiry at acquisition plus the lifetime, and its mirror
cap moves with it.

### Mirror

`build_mirror` computes the cap for each partner: the start of the UTC day
plus the source's lifetime, or plus 30 days without one. A UID is mirrored
with the earlier of its row expiry and that cap, as before. The 7-day refresh
window and `current_carried_mirror` are unchanged, so an unchanged reader gets
the mirror re-set about every 358 days at a 365-day lifetime, against 23 days
at the 30-day cap. The mirror cookie's own `Max-Age` is already 365 days.

tsjs needs no change. The identity-mode reader accepts any `exp` later than
now.

## Adapters

Fastly and Axum build their registry through `partner_registry`, so both get
the `sharedid` default. Cloudflare and Spin build identity with
`IdentityPlatform::default()`: no record store and no providers, with the
registry from `PartnerRegistry::from_ec`. They parse and validate the key, but
no UID is written or mirrored there, so nothing changes for them.

## Consent and privacy

No consent rule changes. A UID still leaves the server only while the EC and
EID-persistence consent hold, the source's vendor gates pass and no opt-out
applies, and withdrawal still replaces the row with a tombstone and expires
the mirror. What changes is retention: a stable ID is held and exposed to
page scripts for up to a year where it was 30 days, bounded by the row's
existing one-year lifetime.

An opt-out a vendor records only on its own servers is seen when the provider
next calls that vendor. A long lifetime on a vendor source does not change
when that call happens, but it does mean the stored ID is served until then.
That is why vendor kinds are not stable by default.

## Failure handling

The lifetime is applied in validation and in the mirror build, which have no
new failure paths. An unreadable clock still stops the page-load write and the
mirror, as today.

## Compatibility and rollout

- A deployment with an enabled `sharedid` provider keeps its SharedID UIDs for 365 days
  after upgrade, where it kept them for 30. A UID already stored keeps its
  earlier `exp` until the provider next writes it.
- A pull-sync partner with `mirror_enabled` has its UID mirrored with a
  365-day `exp`, where it was 30.
- Every other source is unchanged.
- Rollback is safe: `exp` is already an optional number in the row, and an
  older binary reads a far `exp` as it reads any other. An older binary
  rejects the unknown `uid_lifetime_days` key, so remove the key before
  rolling back.

## Related work

[Issue #1548](https://github.com/IABTechLab/trusted-server/issues/1548) and
[pull request #1715](https://github.com/IABTechLab/trusted-server/pull/1715)
give every provider UID a finite lifetime and withhold a UID whose recorded
owner no longer claims its source. They solve a different problem: a UID with
no expiry is never looked up again, so it outlives a renamed or removed
provider.

The two changes meet in validation and in the bound on stored UIDs, and they
pulled in opposite directions for a pull-sync UID. #1715 applies the
reconciliation this design proposed:

- the framework maximum is per source: the source's lifetime when it has one,
  else 30 days, both for a new UID with no stated expiry and for an owned UID
  an older build stored without one, which is bounded from its row's creation.
  A legacy pulled UID refiled between SharedID aliases uses the lifetime of
  the partner that pulled it. The row stores that bound as `exp` only on a
  write with room for every bound the row derives, and every read derives it
  until then, so it never displaces a stored ID.
- a pull-sync UID expires at acquisition plus the lifetime, in place of
  having no expiry, so it is looked up again when that lifetime ends
- its owner gating stays as it is, and removes the stale-owner risk a longer
  lifetime would otherwise extend

## Alternatives

- Raise only the mirror cap. It changes nothing for a UID whose row expiry is
  30 days or less, which is every UID but a pull-sync partner's.
- Raise the 30-day bound for every source. A vendor token would then be
  served after the vendor stops honouring it.
- A provider-kind flag with no configuration. A publisher could not shorten a
  stable source or opt a vendor source in.
- A second, separate retention time per UID, serving an ID after its `exp`.
  It changes the rule that an expired UID is never served, and belongs with
  the seed-retention work that follows this.

## Verification

- `validate.rs`: a lifetime replaces a short and a far relative expiry; an
  earlier exact expiry and a missing one are kept; an expired UID is not
  revived; the refresh time stays clamped to 30 days.
- `mirror.rs`: a partner with a 365-day lifetime caps a UID with no expiry and
  one stated past the lifetime at the lifetime, and keeps one stated within
  it. The existing 30-day tests pass unchanged.
- `registry.rs`: the configured value wins, then the stable default; marking
  an unknown source reports `false`.
- `settings.rs`: bounds 1 and 365 parse and serialize, an unset value is
  omitted, and out-of-range and non-integer values are rejected by name.
- `identity-providers/lib.rs`: `partner_registry` gives a `sharedid` source
  365 days, leaves a vendor source without a lifetime, and honours an
  override.

## Open questions

- Should a returning reader's unchanged SharedID have its row `exp` renewed
  on each visit? Today a cookie that repeats the stored UID causes no write,
  so the 365 days count from the last write, not the last visit.
- Should configuration reject `uid_lifetime_days` above 30 for kinds that
  state a period for a vendor-expired ID (LiveRamp, ID5)? This design
  documents the risk and leaves the choice to the publisher.

## Review log

No agent review rounds have been run yet. CONTRIBUTING.md asks for at least
two before the pull request leaves draft.
