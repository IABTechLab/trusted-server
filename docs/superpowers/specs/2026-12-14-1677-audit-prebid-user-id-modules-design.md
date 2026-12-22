# Detect Prebid User ID modules in `ts audit generate`

Issue: #1677

## Problem

`ts audit generate <url>` writes a draft `trusted-server.toml` from a live page.
It can see Prebid.js and vendor scripts, but the draft does not say which
Prebid User ID modules the publisher configures. Operators migrating a site
inventory them by hand before running `ts prebid client`.

`[integrations.prebid.bundle.modules].user_id` has two meanings that the draft
must not blur:

- omitted: `ts prebid client` uses the curated default preset;
- `[]`: the bundle contains no User ID modules.

Writing `[]` because detection failed would silently remove every User ID
module from the publisher's bundle.

## Goals

- Read the names in `userSync.userIds` from the page's initialized Prebid.js
  configuration. A vendor script or an OpenRTB EID source alone is not proof
  that a module is configured.
- Map names and aliases to bundle module stems through the checked-in
  `user_id_modules.json` registry, and write the deduplicated stems to the
  draft.
- Report unmapped names, and distinguish an unreadable configuration from an
  explicitly empty list.
- Capture names only, never ID values or module parameters.

## Non-goals

- Enabling Prebid, adding `[[integrations.prebid.managed_user_ids]]`, or
  enabling any identity partner.
- Detecting bidder or analytics modules.
- `ts audit ad-templates generate` and `ts audit page`. They share the
  collector and ignore the new field.

## Affected components

Only the host-target `ts` CLI changes. No adapter, the core runtime, or the
browser bundles change: `bundle.modules` is CLI build input that the runtime
parses and ignores. Fastly, Cloudflare, Spin and Axum are unaffected.

## Design

### Collection

`collect_open_page` in
`crates/trusted-server-cli/src/commands/audit/generate/browser_collector.rs`
evaluates one script after GPT polling, so publisher `pbjs.que` callbacks,
which normally call `setConfig`, have already run. The script:

1. Takes the global names Prebid.js records in `window._pbjsGlobals`, because
   a publisher can rename the global. With no registered names it falls back
   to `pbjs`, so a queue-only stub is still observed. Names over 64 characters
   are ignored.
2. For each global that exists, reports one of:
   - `not_initialized`: no `getConfig` function, as with a `{ que: [] }` stub
     whose library never loaded;
   - `unreadable`: `getConfig('userSync')` threw;
   - `absent`: `userSync.userIds` is undefined or null;
   - `malformed`: `userSync.userIds` is not an array;
   - `listed`: the string `name` of each entry, untrimmed as Prebid.js
     compares it, plus a count of
     entries whose name is missing, not a string, longer than 128 characters
     or beyond the 64th entry, and whether `userSync.retainConfig` is
     anything other than `false`.
3. Returns only those names and counts. Entry objects, `params`, `storage` and
   stored values never cross the CDP boundary.

The result is stored on `CollectedPage::prebid_user_ids` as
`PrebidUserIdEvidence`: `NotCollected`, `Failed { reason }` for an evaluation,
decode or timeout failure, or `Read { instances }`, where an empty list means
no Prebid global was found. The field uses `#[serde(default)]`.

Prebid.js 10.26.0, the version the generated bundle pins, resolves a
configured name against each submodule's `name` and `aliasName` ignoring case
(`modules/userId/index.ts`). The registry lookup ignores ASCII case. A name
that only Unicode case folding would match is reported as unmapped, which
keeps it out of the bundle rather than guessing.

In the same version, `setConfig` replaces the whole `userSync` topic
(`src/config.ts`), and the userId listener keeps submodules from earlier calls
unless that call set `retainConfig: false`, which defaults to `true`. Because
the topic is replaced, the live `retainConfig` belongs to the same call as the
live list. An empty list is a special case: `updateSubmodules` returns before
replacing anything when the new list has no valid entries, so an empty list
never removes a running module, whatever `retainConfig` says. A non-empty live
list is therefore the complete set of running modules only when
`retainConfig` is `false`; otherwise it is a lower bound, and an empty live
list says nothing about which modules run.

### Registry

`user_id_modules.json` is compiled into the CLI with `include_str!`, because
`ts audit` runs outside a repository checkout. `PrebidUserIdModuleRegistry`
moves from a private `ts prebid client` type to a shared one with a
non-failing `resolve(name)` that returns a module, unknown, or ambiguous
result. `ts prebid client` keeps its existing errors by matching on that
result, so both commands share one matching rule.

### Selection

`detect_user_id_modules` in the new `generate/prebid_user_ids.rs` merges names
from every global, in first-seen order without duplicates, and resolves each.
Unknown and ambiguous names are unmapped. The result is:

| Observation                                                                | `user_id` in the draft            |
| -------------------------------------------------------------------------- | --------------------------------- |
| At least one name maps to a module                                         | Sorted, deduplicated stems        |
| Every global lists an empty array                                          | Not written; reported as empty    |
| Names exist but none maps                                                  | Not written                       |
| `not_initialized`, `unreadable`, `absent`, `malformed`, or unnamed entries | Not written                       |
| A read failure, or Prebid script evidence but no global                    | Not written                       |
| No Prebid global and no Prebid script evidence                             | Not written, and nothing reported |

`absent` is treated as inconclusive rather than as an empty list. Publishers
often call `setConfig` lazily or only after consent, so a missing key at read
time does not show that the publisher configures no modules. When at least
one name maps, problems with other globals are reported but do not block the
selection.

The draft therefore never writes `user_id = []`. `[sharedId]` followed by
`[]` leaves SharedID running while the live list is empty, with or without
`retainConfig: false`, and writing `[]` would remove it from the bundle. An
empty list is still reported distinctly from an unreadable configuration. A
non-empty mapped list is written even though earlier calls might have
configured more modules, because the usual page calls `setConfig` once. The
draft comment says earlier modules are replaced when every global was read
and set `retainConfig: false` on a non-empty list, noting that unmapped names
may still run unbundled, and otherwise says that modules configured only by an
earlier call are not listed. A global with an empty list beside another
global's names gets its own note, because Prebid.js ignored that list and the
global may still run modules from an earlier call.

### Draft output

`apply_to_draft` replaces the starter config's commented
`[integrations.prebid.bundle.modules]` block. A selection writes an active
table with `user_id`, keeps `bidder` as a commented placeholder with a note
that `ts prebid client` requires it, and adds comments for unmapped names and
per-global problems. An inconclusive result keeps the commented block and adds
a comment with the reason. `[integrations.prebid]` stays `enabled = false`.

The block is matched verbatim. A unit test asserts that
`trusted-server.example.toml` contains it exactly once, so editing the example
fails a test instead of silently dropping the selection.

The command summary prints a `Prebid User ID modules:` line with the stems,
or the inconclusive reason, including an explicitly empty list, plus unmapped
names and the per-global notes. The line carries the notes itself because it
is also printed when `--no-config` skips the draft. It prints nothing when the read succeeded and found no Prebid global
and no Prebid script evidence.

## Configuration

No new key. The audit writes the existing
`[integrations.prebid.bundle.modules].user_id`, whose default (omitted) and
validation are unchanged. The written draft still passes source-config and
deploy validation, which the runtime parse of `PrebidBundleModulesConfig`
(`deny_unknown_fields`, `bidder` defaulting to empty) allows.

## Consent and privacy

The audit's existing consent stub stays in effect unless the operator passes
`--no-assume-consent`. Only configured module names leave the page. Names are
page-controlled: they are written to TOML only as comments with control
characters replaced, and to the terminal through `escape_terminal_text`.
Module stems come from the registry, never from the page.

## Failure handling

Reading each global is wrapped in `try`/`catch`, so a throwing getter marks
that global `unreadable` without hiding the others. A CDP evaluation error,
timeout or decode failure becomes `Failed` and an inconclusive result; it never
fails the audit. A missing registry anchor in the starter config fails the
command with an explicit error rather than writing a partial draft.

## Compatibility and rollout

Drafts for pages without Prebid are unchanged unless the in-page read itself
fails, which adds an explanatory comment. Pages with Prebid
gain either an active `bundle.modules` table or explanatory comments. Existing
operator configs are not touched: `ts audit generate` writes a new draft and
refuses to overwrite without `--force`. Older serialized `CollectedPage` values
deserialize with `NotCollected`.

## Limitations

- When a page registers a custom global in `_pbjsGlobals`, a separate `pbjs`
  stub is not read.
- Only the main frame is read; Prebid running only in an iframe is reported
  as inconclusive when its script is seen in the main document, and otherwise
  missed.
- Configuration that is applied only after a later user action is not seen.
- A publisher whose `setConfig` is deferred past the settle window is
  reported as `absent`, which keeps the curated preset.
- Only the latest `setConfig` call is visible. Modules configured only by an
  earlier call are missing from a written selection, and a later `userSync`
  call without `userIds` makes the list `absent` while its modules keep
  running.

## Testing

- Unit tests for selection: names and aliases (`sharedId`, `pubCommonId`), a
  case variant, unknown names, empty lists with and without retention,
  completeness, an empty list beside a named list, unnamed entries, multiple
  globals, every unreadable state, and a page without Prebid.
- Draft tests: the anchor exists once; written and inconclusive drafts,
  including an empty list,
  parse and pass deploy validation; a page-controlled name containing a
  newline and a table header stays inside a comment.
- `run_generate` tests with a fake collector check the written draft, that
  Prebid stays disabled without `managed_user_ids`, and the summary line.
- Chrome fixtures, run by `scripts/test-cli.sh` and the CI browser job, load
  stub pages for a custom `_pbjsGlobals` name with sentinel `params`,
  `storage` and values, a queue-only stub, a throwing `getConfig`, an empty
  list with and without retention, an absent key, a throwing `name` getter
  beside a healthy global, and a page without Prebid. They assert the reported
  states and that no sentinel reaches the collected evidence.
- Runtime check: `ts audit generate` against local pages that load the
  generated Prebid.js 10.26.0 bundle, including `[sharedId]` followed by `[]`
  with and without `retainConfig: false`, then `ts prebid client` on a draft
  selection to confirm the manifest's User ID modules.

## Review log

- Round 1 (Claude Code, Sonnet): no blocking findings. Verified the Prebid.js
  10.26.0 name matching, `_pbjsGlobals`, the registry alias and the runtime
  schema. The in-page read trimmed names that Prebid.js compares untrimmed;
  it now reports names unchanged. Clarified ASCII case matching, when the
  summary stays silent, and the custom-global limitation.

- Round 2 (Claude Code, Opus): one blocking finding. Prebid.js keeps modules
  from earlier `setConfig` calls by default, so `[sharedId]` followed by `[]`
  produced `user_id = []` while SharedID was running. Confirmed in the pinned
  source; `[]` is now written only when every global sets
  `retainConfig: false`, and an empty retaining list is inconclusive. Also
  isolated each global's read so a throwing getter cannot hide the others,
  corrected the case-folding and `try`/`catch` claims, and listed the
  latest-call limitation.

- Round 3 (Claude Code, Sonnet): no blocking findings. Confirmed against the
  pinned source that the live `retainConfig` comes from the same call as the
  live list, that `setDefaults` and `mergeConfig` cannot fake either, and that
  no path writes `[]` while modules may run. Added a unit test for an empty
  non-retaining list beside an absent global.

- Runtime check after round 3: against the real Prebid.js 10.26.0 bundle,
  `[sharedId]` followed by `[]` with `retainConfig: false` still resolved a
  SharedID, so the round 2 rule wrote `[]` while a module ran. The pinned
  `updateSubmodules` returns early for an empty list. The audit now never
  writes `[]` and reports an empty list as inconclusive; `retainConfig: false`
  only marks a non-empty selection as complete.

- Round 4 (Claude Code, Sonnet): no blocking findings. Confirmed against the
  pinned `updateSubmodules` that no path writes `user_id = []` and that the
  spec, guide and draft comments agree with the code. Softened the
  `retainConfig: false` draft comment, because Prebid.js also keeps earlier
  modules when every entry of the new list is invalid.

- PR review fixes: an empty list beside another global's names no longer marks
  the selection complete and is noted for that global, and the summary line now
  carries the per-global notes, so it stays complete under `--no-config`.
