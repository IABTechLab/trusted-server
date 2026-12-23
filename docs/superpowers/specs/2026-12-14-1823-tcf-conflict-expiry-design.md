# TCF conflict detection and per-source expiry (#1823)

**Issue:** #1823
**Date:** 2026-12-14
**Status:** Approved design

## Problem

A request can carry two decoded TCF sources: the standalone TC string
(`ctx.tcf`) and the EU TCF section inside GPP (`ctx.gpp.eu_tcf`). The decode
pipeline in `build_consent_context`
(`crates/trusted-server-core/src/consent/mod.rs`) settles them in two steps,
conflict resolution then expiry. Both steps are wrong.

1. **Storage disagreements are not conflicts.** `apply_tcf_conflict_resolution`
   compares only `allows_eid_transmission` (Purpose 1 AND Purpose 4). A
   standalone string with P1 yes / P4 no and a GPP string with P1 no / P4 no
   both compare as "no", so the sources look equal and the standalone string
   stays effective. Under GDPR, `allows_ec_creation` reads its Purpose 1 and
   creates an Edge Cookie (EC), although the GPP string refused storage.
   Restrictive mode exists to prevent exactly this.
2. **Expiry runs after a winner is chosen.** When the GPP string wins, it is
   cloned into `ctx.tcf` and the original standalone string is gone. If the
   GPP string was expired, `apply_expiration_check` then clears `ctx.tcf` and
   `gpp.eu_tcf`, leaving no TCF at all, so an expired string has wiped out a
   fresh one. Moving the call earlier is not enough on its own: the current
   body returns early when the effective source is fresh, which leaves an
   expired alternative in place for conflict resolution to pick.

## Goals

- Restrictive mode refuses EC creation for standalone P1 yes / P4 no plus GPP
  P1 no / P4 no.
- An expired source never replaces a fresh one, in either direction.
- The pipeline order is fixed in one function, which production and tests
  both call.
- Tests cover both cases, and the guides describe the new behavior.

## Non-goals

- Disagreements on vendor bits or on purposes other than 1 and 4. Vendor
  conflicts are a separate policy question that touches #1684 / #1819.
- Paths that build a context without conflict resolution on purpose:
  `build_context_from_signals` callers in `auction/orchestrator.rs` tests and
  `benches/consent_decode.rs`, and the stored-row check that #1819 adds.
- Proxy mode, which never decodes TCF.
- The default `max_consent_age_days` and what happens to identity after
  consent ages out (#1687).

## Design

### Pipeline order

```mermaid
flowchart TB
  A["build_context_from_signals<br/>decode ctx.tcf and ctx.gpp.eu_tcf"] --> B["detect jurisdiction"]
  B --> S
  subgraph S["settle_tcf_sources(ctx, config)"]
    direction TB
    E["apply_expiration_check<br/>drop each expired source on its own"] --> C["apply_tcf_conflict_resolution<br/>compare consent levels of the fresh sources"]
  end
  S --> G["apply_gpc_us_privacy"]
  G --> L["log_consent_context"]
```

Add a private `settle_tcf_sources(ctx: &mut ConsentContext, config:
&ConsentConfig)` that calls `apply_expiration_check` and then
`apply_tcf_conflict_resolution`. `build_consent_context` replaces its two
calls with this one. Tests that exercise the combined behavior call
`settle_tcf_sources`, so they cannot rebuild the steps in the wrong order.

### Per-source expiry

Keep the name and signature of `apply_expiration_check`. #1819 calls it
directly from `stored_consent_denies_any_vendor`, and keeping it means that
call compiles unchanged and gains the stricter behavior.

New body:

1. Return when `config.check_expiration` is false. Otherwise read the clock
   once, so both sources are judged against the same moment.
2. If `ctx.tcf` is expired, record its age in days and set it to `None`.
3. If `ctx.gpp.eu_tcf` is expired, record its age in days and set it to
   `None`.
4. If neither was dropped, return without logging.
5. If a fresh source remains (`effective_tcf(ctx).is_some()`), emit one
   `log::info!` line naming each expired source with its age and the fresh
   source that governs, then return. `ctx.expired` stays `false`.
6. Otherwise emit one `log::warn!` line with each expired source's age, set
   `ctx.expired = true`, and recompute `ctx.gdpr_applies` from the raw signals
   as today.

Each request with an expired source logs exactly one line.

The body no longer looks at the effective source before dropping, so there is
no early return that can leave an expired alternative in place. Because it
now runs first, `ctx.tcf` is always the original standalone string at that
point, never a GPP clone.

`ctx.expired` therefore means: at least one decoded TCF source was dropped for
age and no fresh source remains. A reader with one fresh and one expired
string is not expired, so `allows_proxy_ec_disclosure` keeps working for them.

### Conflict detection by consent level

Add a private ordered enum and a classifier:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TcfConsentLevel {
    /// Purpose 1 refused: no storage, no EIDs.
    RefusesStorage,
    /// Purpose 1 granted, Purpose 4 refused: storage only.
    StorageOnly,
    /// Purposes 1 and 4 granted: storage and EID transmission.
    StorageAndEids,
}

fn tcf_consent_level(tcf: &types::TcfConsent) -> TcfConsentLevel {
    if !tcf.has_storage_consent() {
        TcfConsentLevel::RefusesStorage
    } else if tcf.has_personalized_ads_consent() {
        TcfConsentLevel::StorageAndEids
    } else {
        TcfConsentLevel::StorageOnly
    }
}
```

The classifier checks Purpose 1 first, so P1 no / P4 yes is
`RefusesStorage`. That matches every consumer: EID gating goes through
`allows_eid_transmission` (P1 && P4), and no consumer reads Purpose 4 on its
own.

EID transmission requires storage (`allows_eid_transmission` is P1 && P4), so
these three levels are the only combinations that matter, and they are totally
ordered. Two sources can never disagree in opposite directions on storage and
EIDs. Comparing levels is therefore the same as comparing storage consent and
EID consent separately, which is what the issue asks for, without a split-case
branch.

`apply_tcf_conflict_resolution` compares
`tcf_consent_level(standalone)` with `tcf_consent_level(gpp)`:

| Mode          | Equal levels    | Different levels                                                             |
| ------------- | --------------- | ---------------------------------------------------------------------------- |
| `restrictive` | keep standalone | pick the lower level                                                         |
| `permissive`  | keep standalone | pick the higher level                                                        |
| `newest`      | keep standalone | `select_newest_signal`; inside the freshness threshold, pick the lower level |

As today, the winner is a whole TC string. When GPP wins it is cloned into
`ctx.tcf`; when standalone wins nothing changes. Downstream readers
(`allows_ec_creation`, `has_explicit_ec_withdrawal`, `explicit_refusal`,
`gate_eids_by_consent`, `allows_eid_persistence`, vendor checks) keep reading
`effective_tcf` and do not change.

The conflict log line adds both levels, for example
`TCF conflict detected; mode=Restrictive, standalone=StorageOnly,
gpp=RefusesStorage, selected=gpp`.

### Behavior change for the newly detected conflicts

In restrictive mode, a reader with standalone P1 yes / P4 no and GPP P1 no now
has an effective storage refusal. Every consumer of the effective Purpose 1
follows it:

- `allows_ec_creation` blocks EC creation under GDPR, and in US states when
  no US opt-out decides first.
- `has_explicit_ec_withdrawal` fires under GDPR, and in US states with no US
  opt-out signal, so an EC the reader already holds is expired and
  tombstoned, not only blocked from creation.
- `explicit_refusal` does the same in non-regulated and unknown
  jurisdictions.
- `consent_allows_server_side_auction` blocks the server-side auction when
  GDPR applies or the jurisdiction is GDPR or unknown.

This is intended: the current GPP string refuses storage, and creation,
withdrawal and the auction gate stay consistent. The PR description calls out
each of these.

## Tests

All in the `consent/mod.rs` test module, using `TcfBuilder`. Tests marked
**red** are written first and confirmed failing on the current code. Tests
marked **regression** already pass, because the current code reaches the
right answer by a different route; they pin the behavior through the new
order.

Conflict detection (`apply_tcf_conflict_resolution`):

- **Red** `restrictive_conflict_picks_gpp_storage_refusal_over_standalone_storage_only`:
  standalone P1 yes / P4 no, GPP P1 no / P4 no, GDPR jurisdiction. The
  effective TCF refuses Purpose 1, `allows_ec_creation` is `false`,
  `has_explicit_ec_withdrawal` is `true`, and
  `consent_allows_server_side_auction` is `false`.
- **Red** `permissive_conflict_picks_gpp_storage_only_over_standalone_refusal`:
  standalone P1 no / P4 no, GPP P1 yes / P4 no, permissive mode. GPP wins and
  `allows_ec_creation` is `true`. (The pair is this way round because today
  both sides compare as "no" and the standalone string is kept, so the test
  fails before the fix.)
- **Red** `storage_conflict_selects_the_expected_source_in_every_mode`: one
  table of storage-only versus storage-refusing pairs, in both directions.
  Restrictive keeps a stricter standalone string and permissive keeps a
  granting one. Newest, inside the freshness threshold, picks the refusal
  whichever source holds it; outside the threshold, it picks the newer string
  whether that is a grant or a refusal and whichever source it is, so newest
  never falls back to restrictive outside the threshold. The cases where GPP
  should win fail on the current code; the cases where the standalone string
  should win pin that direction. Mutating any branch of the mode selection,
  or the newest timestamp comparison, fails a case.
- **Red** `tcf_consent_level_orders_every_purpose_combination`: all four
  (P1, P4) combinations classify as expected, including P1 no / P4 yes as
  `RefusesStorage`, and the levels order
  `RefusesStorage < StorageOnly < StorageAndEids`. Red until the function
  exists.
- Existing `conflict_resolution_*` tests keep passing unchanged.

Per-source expiry (`settle_tcf_sources`):

- **Red** `expired_gpp_tcf_never_replaces_fresh_standalone`: fresh standalone
  P1 yes / P4 yes, expired GPP P1 no. Restrictive mode would pick GPP if it
  were fresh. The effective TCF is the fresh standalone string, `gpp.eu_tcf` is
  `None`, `ctx.expired` is `false`, and `allows_proxy_ec_disclosure` is `true`
  in a GDPR jurisdiction.
- **Regression** `expired_standalone_tcf_never_replaces_fresh_gpp`: expired
  standalone P1 no, fresh GPP P1 yes / P4 yes. The effective TCF is the fresh
  GPP string, `ctx.expired` is `false`, and `allows_proxy_ec_disclosure` is
  `true` in a GDPR jurisdiction.
- **Regression** `both_tcf_sources_expired_marks_context_expired`: both
  expired. Neither source remains, `ctx.expired` is `true`, and `gdpr_applies`
  stays `true` because the raw signals remain.
- **Red** `expiration_check_drops_expired_gpp_beside_fresh_standalone`: calls
  `apply_expiration_check` directly, the way #1819's stored-row check does,
  with a fresh standalone string and an expired GPP string. `gpp.eu_tcf` is
  `None` and `ctx.tcf` is kept. Today the early return leaves the expired GPP
  string in place.
- Existing `expired_standalone_tcf_falls_back_to_fresh_agreeing_gpp_tcf`
  switches from calling the two steps by hand (in the old order) to calling
  `settle_tcf_sources`.
- Existing `expiration_clears_gpp_embedded_tcf` keeps passing unchanged.

Focused check: `cargo test -p trusted-server-core consent::`. Before the PR,
run the full CI gates listed in `AGENTS.md`.

## Documentation

- `docs/guide/gdpr-compliance.md`: state that the two TCF strings conflict
  when they disagree on storage (Purpose 1) or EID transmission (Purposes 1 and
  4), and change "after conflict resolution and expiration checks" to say
  expired strings are dropped first and conflict resolution chooses among the
  fresh ones.
- `docs/guide/configuration.md`, `[consent]`: add the same definition of a
  conflict next to `conflict_resolution.mode`, and note that an expired string
  never takes part in conflict resolution.
- `crates/trusted-server-core/src/consent_config.rs`: update the doc comments
  on `ConsentConfig::conflict_resolution` and `ConflictMode` to match.
- `consent/mod.rs`: update the doc comments on `apply_expiration_check` and
  `apply_tcf_conflict_resolution`.

## Coordination

PR #1819 calls `apply_expiration_check`. Its signature does not change, so
whichever PR merges second only rebases. The PR mentions this to its author.
