# Show readers that their GPC signal was honored

## Status and requirements

Issue #1691. California's regulation 11 CCR §7025(c)(6) requires a business to
display whether it processed a consumer's opt-out preference signal as a valid
request to opt out of sale or sharing. Trusted Server makes that decision at
the edge, but nothing exposed it to the page, so a publisher had no way to show
it.

Requirements:

- A document requested with `Sec-GPC: 1` from a US-state jurisdiction exposes
  the decision; one without the header does not.
- The value is per reader. It must never be stored in a shared template or
  replayed by a shared cache to another reader.
- No new configuration key. Existing documents without an honored signal are
  unchanged.

## Contract

The page reads `window.tsjs.privacy.gpcHonored`. The issue's example used
`window.__tsjs`, but `window.tsjs` is the existing page namespace (the core
bundle and the injected ad scripts use it), while `__tsjs_*` names are flat
internal flags. It is `true` when the signal
was honored. Otherwise `window.tsjs.privacy` is left undefined rather than set
to `false`: Trusted Server makes no claim about readers whose signal it did not
process as an opt-out.

The injected script merges into existing objects:

```js
var t = (window.tsjs = window.tsjs || {})
;(t.privacy = t.privacy || {}).gpcHonored = true
```

The core bundle keeps properties set before it loads (`w.tsjs ??= {}`), so the
order of this script relative to the bundle does not matter. `TsjsApi` gains an
optional `privacy` field.

## Honored decision

`consent::gpc_honored(ctx, config)` is the single definition:

- `ctx.gpc` is true (the request sent `Sec-GPC: 1`);
- the jurisdiction is `UsState(_)`, including `UsState("US")` for an
  unresolved state and readable regions admitted by `all_states`;
- `consent.us_privacy_defaults.gpc_implies_optout` is true.

The jurisdiction condition matches where GPC is processed as an opt-out of sale
or sharing: `apply_gpc_us_privacy` builds the US Privacy opt-out only for
`UsState`. Elsewhere GPC is handled as a storage or disclosure refusal, not as
the sale/sharing opt-out the regulation asks the business to display, so those
readers see no value. Non-regulated and unknown jurisdictions block EC
creation on GPC, and every jurisdiction blocks EC disclosure on GPC. GDPR
creation follows TCF Purpose 1 only.

The configuration condition follows the operator's stated policy. The setting
is documented as "treat `Sec-GPC: 1` as sale opt-out". With it off, the edge
constructs no US Privacy opt-out, and the page does not claim that it processed
a sale/sharing opt-out. GPC still blocks EC creation and EC disclosure in that
configuration. An operator who turns the setting off takes responsibility for
the regulation's display requirement.

The value reports the edge's decision: no new EC, any held EC withdrawn, no EC
disclosure through creative proxies or click redirects, and a constructed US
Privacy opt-out when the request carries no US Privacy string. Two cases build
no opt-out string, yet still apply the EC refusals and expose the value:

- Consent proxy mode, which forwards raw signals without decoding.
- A request that already carries a US Privacy string.

What bidders receive in those cases is tracked by the bidstream issues below.

## Delivery

The publisher computes the decision once per request from the request's
`ConsentContext` and carries it on the request-scoped response parameters, next
to the existing request-only trace bootstrap. Each assembly path delivers it as
follows:

| Path                                                      | Delivery                                          |
| --------------------------------------------------------- | ------------------------------------------------- |
| Inline document (streaming, buffered, async EOF driver)   | Start of `<head>`, with the other injected config |
| Shared template, cache miss (store, then assemble)        | Per-reader seam before `</body>`                  |
| Shared template, cache hit (both finalizers)              | Per-reader seam before `</body>`                  |
| Shared-authorized miss bypassed after the transform       | Per-reader seam payload that replaces the marker  |
| Conditional `GET` document request                        | Validators dropped; full document                 |
| Range-associated bypass, non-HTML, pass-through responses | Not rewritten; no value                           |
| HTML `HEAD` response                                      | No document; the privacy stamp also applies       |
| Non-HTML response, such as an image's `304`               | No value; the origin's caching policy is kept     |

The head injection is cleared under the shared assembly mode, as the trace
bootstrap is, so the stored template never carries it. The seam script is
emitted independently of the ad stack. A GPC reader is often one whose ad stack
did not run, and that reader's seam would otherwise be empty.

Under a shared template, the value is set at body end, so page code must read
it after `DOMContentLoaded`. The publisher guide documents this.

Two documents carry no value, as other request-only injections do:

- An inline document without a `<head>` element, because the head handler
  never fires.
- A shared-authorized document whose origin bytes collide with the
  transform-owned seam placeholder. Trusted Server serves that document
  without any seam rather than guess a position.

Both are origin markup anomalies rather than supported page shapes.

## Cache privacy

A document carrying the value is reader-specific. Template hits and assembled
misses are already `private, no-store`. Inline HTML keeps the origin's caching
directives when the ad stack did not run. An HTML response is now also stamped
private whenever the decision is honored, so a downstream shared cache cannot
replay `gpcHonored = true` to another reader. The decision holds for every
request the reader makes, but only HTML can carry the value, so the reader's
other responses, such as an image's `304`, keep the origin's policy and
validators.

A `GET` document request from an honored reader is sent to the origin without
its validators. The browser may hold a
public copy it stored before the signal was honored, and a `304` would make it
reuse that copy, which has no value. Honored documents are `no-store`, so the
browser stores no later copy, and the full fetch costs little. Unlike the ad
stack, this keeps `Range` and `If-Range`: a range response is never rewritten,
so dropping them would only turn a partial download into a full one. Other
methods keep their preconditions, so a conditional write still fails with
`412`. A non-HTML document navigation, such as a PDF, is indistinguishable
before the origin answers, so its revalidation also returns the full file.
Recovering its `304` would need a second origin request after the first
response revealed the content type.

Residual: a downstream shared cache in front of Trusted Server could still
serve a cached, non-honored public document to a GPC reader, which would then
show no value. Preventing that would require `Vary: Sec-GPC` plus geography on
every HTML response, which costs cacheability for all readers. That trade-off
is left out of scope.

## Related limits

Issue #1697 tracks forwarding GPC to bidders when a US Privacy string is also
present. Browser-supplied EIDs in the auction are gated by TCF, not GPC, and
are tracked with the other bidstream opt-out work. The page value reports the
edge's decision described above. It does not change bidstream signals.

## Verification

- Unit: the predicate across listed state, unresolved US state, no GPC,
  non-regulated, GDPR, unknown, and `gpc_implies_optout = false`.
- Route level through `handle_publisher_request` and both finalizers:
  - shared-template miss exposes the value to the GPC reader that built it
    while the stored template has none;
  - later hits expose it exactly once only to honored readers, including a
    prefetch whose ad stack is off;
  - inline documents expose it in `<head>`;
  - a GPC-honored inline document with the ad stack off is `private, no-store`,
    and the same request without GPC keeps the origin policy;
  - a conditional navigation from an honored reader, without the ad stack,
    reaches the origin without `If-None-Match` and `If-Modified-Since` under
    `inline` and `esi`, and its document carries the value; without GPC both
    headers are kept;
  - an honored reader's range navigation keeps `Range` and `If-Range`, and a
    conditional `POST` document write keeps `If-None-Match`;
  - an honored reader's image revalidation forwards its validator and keeps
    the origin's `Cache-Control` and ETag.
- The async EOF driver keeps the value.
- A shared-authorized response that bypasses after the transform delivers the
  value once through the seam payload and stores nothing.
- `gpc_implies_optout = false` exposes nothing at route level.
- During development, each of these mutations made a test fail:
  - removing each delivery seam;
  - leaking the value into the template;
  - dropping the hit assignment or the privacy stamp;
  - ignoring the jurisdiction or the operator setting.
- Proxy mode with `Sec-GPC: 1` from a US state still reports the value
  honored.

## Review log

- Round 1: an independent review checked the spec against the implementation
  and every publisher assembly path. It found no blocking issue. It asked for:
  - the placeholder-collision and missing-`<head>` residuals;
  - the proxy-mode and existing US Privacy string limits;
  - an accurate `gpc_implies_optout` rationale;
  - route tests for the post-transform bypass and the disabled setting.

  All were added.

- Round 2: a separate independent review rechecked the revision. It found one
  overclaim: GPC does not block GDPR EC creation. It also asked the publisher
  guide to state the bidstream limits, the complete list of unrewritten
  responses, and the CSP limit, and asked for a proxy-mode test. All were
  corrected. No blocking findings remained.

- Round 3: the pull request review found two delivery gaps. The privacy stamp
  also rewrote an honored reader's image and script `304`s to `no-store`
  without validators. A conditional navigation where the ad stack did not run
  still received a `304`, so the browser showed a copy without the value. The
  stamp now applies to HTML responses only, and an honored reader's document
  request drops its validators and range.

- Round 4: the pull request review asked to keep a write's preconditions and a
  non-HTML navigation's range, and to scope the missing-`<head>` limit to
  inline documents. The validator strip now applies to `GET` only and keeps
  `Range` and `If-Range`. The guide now scopes the missing-`<head>` limit to
  inline documents. A non-HTML document's revalidation still returns the full
  file.
