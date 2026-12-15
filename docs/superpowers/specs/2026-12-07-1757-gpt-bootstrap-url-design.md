# One first-party URL for the GPT bootstrap

Status: Implemented.

Issue: [#1757](https://github.com/IABTechLab/trusted-server/issues/1757).

## Problem

Trusted Server gives the GPT bootstrap script, `gpt.js`, two first-party URLs.

- The HTML attribute rewriter, `GptIntegration::rewrite` in
  `crates/trusted-server-core/src/integrations/gpt.rs`, replaces any
  `src` or `href` that `is_gpt_script_url` accepts with
  `/integrations/gpt/script`. It drops the query. Preload links go through
  the same rewrite.
- The TSJS GPT guard, `rewriteUrl` in
  `crates/trusted-server-js/lib/src/integrations/gpt/script_guard.ts`, maps
  every URL on the GPT host to `/integrations/gpt` plus the upstream path,
  query and fragment. A runtime-inserted `gpt.js` becomes
  `/integrations/gpt/tag/js/gpt.js`.

A page that preloads `gpt.js` in HTML and inserts the script from JavaScript
therefore preloads one URL and loads another. Browsers match preloads by URL,
so GPT downloads twice and Chrome logs an unused-preload warning. A static
`<script src>` tag is unaffected because the server rewrites its tag and its
preload alike.

```mermaid
flowchart TD
    A["securepubads.g.doubleclick.net/tag/js/gpt.js?q"] --> B{How the page loads it}
    B -->|"HTML src or href, including preload"| C["Server rewriter<br/>/integrations/gpt/script, query dropped"]
    B -->|"runtime insert, setter, document.write, dynamic preload"| D["TSJS guard<br/>/integrations/gpt/tag/js/gpt.js?q#hash"]
    C --> E["handle_script_serving fetches script_url"]
    D --> F["handle_pagead_proxy fetches the GPT host, same path and query"]
```

The current tests do not catch the split. The GPT Rust tests never read the
shared URL corpus, and `test/integrations/lockr/url_collision.test.ts`
expects the path-preserving URL for the GPT bootstrap rows.

## Invariant

For any URL that Trusted Server recognises as the GPT bootstrap, the server
rewriter and the TSJS guard produce the same first-party URL. That URL is:

```
/integrations/gpt/script[?<query>]
```

- `<query>` is the original query as serialized by a WHATWG URL parser. Rust's
  `url` crate and the browser `URL` class both implement that parser.
- An empty query (`gpt.js?`) produces no `?`.
- The fragment is dropped.

The TSJS guard prefixes the page origin, as it does today. The server emits
the root-relative path, as it does today.

The rest of the GPT cascade (`/pagead/*` and every other `/tag/*` path) stays
path-preserving and keeps its fragment handling. Only the bootstrap changes.

## Decisions

### Keep the bootstrap query

`gpt.js` is loaded with a query in the wild. The common one is
`?network-code=<code>`, which some pages add by string concatenation at
runtime. One header-bidding wrapper's release notes describe appending it "so
Funding Choices loads via that network". Today a runtime-inserted
`gpt.js?network-code=…` reaches Google with its query. Dropping the query at
both rewriters would remove that. Keeping it also fixes static tags, which
lose the query today.

A preload and its script carry the same query on a page without Trusted
Server. With this design they still match.

### Keep the fixed route and `script_url`

`/integrations/gpt/script` keeps serving the configured `script_url`. That
route now also serves runtime-inserted bootstraps, which previously bypassed
`script_url` through `/integrations/gpt/tag/js/gpt.js`.

`handle_script_serving` forwards the incoming query to `script_url`:

- With no incoming query, or an empty one, it fetches `script_url` unchanged.
- If `script_url` has no query, it appends `?<query>`.
- If `script_url` has a query, it appends `&<query>` after the configured one.
  It does not de-duplicate keys; upstream sees both values in that order.

The host stays fixed by configuration, so forwarding the query does not let a
page choose the upstream. `handle_pagead_proxy` already forwards arbitrary
queries to the GPT host.

Caching does not change. Both GPT routes already go through
`finalize_gpt_asset_response`, which sets the same `Cache-Control`, validator
and `Vary` headers. A distinct query is a distinct cache key, as it is
upstream.

The path-preserving alternative, where the server rewriter emits
`/integrations/gpt/tag/js/gpt.js?…`, was rejected. HTML-rewritten tags would
then bypass `script_url` unless that route special-cased the bootstrap path.

### Share URL parsing with Lockr and Permutive

`is_gpt_script_url` switches to `parse_sdk_network_url` in
`crates/trusted-server-core/src/integrations/sdk_url.rs`. The host and path
checks stay the same: host `securepubads.g.doubleclick.net`, path
`/tag/js/gpt.js`, both ASCII case-insensitive.

The shared parser follows the browser on the spellings where today's Rust
check does not:

| Raw attribute                       | Browser loads              | Today's server rewriter | After the change |
| ----------------------------------- | -------------------------- | ----------------------- | ---------------- |
| `\\securepubads…/tag/js/gpt.js`     | Google `gpt.js`            | Leaves it               | Rewrites it      |
| ` //securepubads…/tag/js/gpt.js`    | Google `gpt.js`            | Leaves it               | Rewrites it      |
| `https:securepubads…/tag/js/gpt.js` | Depends on the page's base | Rewrites it             | Leaves it        |

The last row follows the Lockr and Permutive policy for base-dependent
shorthand. See
[SDK URL ownership](2026-10-16-1199-sdk-url-ownership-design.md#input-forms).

The TSJS guard keeps its own GPT host check, which resolves against the page
URL. The shared corpus already covers that check for every guard. The guard
adds only the bootstrap path check, using the same case-insensitive path
comparison as Rust.

The guard's `document.write` layer skipped HTML that did not contain the
lowercase GPT host, so an uppercase host written through `document.write`
escaped the guard. That fast path now compares case-insensitively, like the
guard's other layers and the server.

### Character references in HTML

`lol_html` returns attribute values without decoding character references, and
`set_attribute` escapes only double quotes. A tag written as
`gpt.js?a=1&amp;b=2` therefore yields
`/integrations/gpt/script?a=1&amp;b=2` in the served HTML. The browser decodes
that to `?a=1&b=2`, the same URL the TSJS guard produces for a script assigned
`gpt.js?a=1&b=2`. A Rust test pins this round trip.

Numeric references need one step more. A `#` in `&#038;`, the way some CMSs
write `&`, would start a URL fragment and cut the query short. Before
matching, the rewriter replaces each numeric reference with its character and
writes a referenced `&` back as `&amp;`. `gpt.js?network-code=123&#038;ver=6.4`
therefore yields `/integrations/gpt/script?network-code=123&amp;ver=6.4`, which
the browser decodes to the URL the guard produces for a runtime insert. Named
references contain no `#` and stay as they are.

## Shared corpus

`crates/trusted-server-js/lib/test/fixtures/sdk-url-ownership.json` gains an
optional `bootstrapRoute` field. When present, it is the exact first-party path
and query that both rewriters must produce for that row. A row with
`bootstrapRoute` must have owner `gpt`. GPT-owned rows without it are cascade
URLs, which the server leaves alone and the guard maps path-preserving.

Rows to add or update:

| Row                            | URL                                                            | `bootstrapRoute`                                        |
| ------------------------------ | -------------------------------------------------------------- | ------------------------------------------------------- |
| GPT canonical (existing)       | `https://securepubads.g.doubleclick.net/tag/js/gpt.js`         | `/integrations/gpt/script`                              |
| GPT query mentions Lockr (ex.) | `…/tag/js/gpt.js?ref=aim.loc.kr`                               | `/integrations/gpt/script?ref=aim.loc.kr`               |
| GPT network code               | `…/tag/js/gpt.js?network-code=123`                             | `/integrations/gpt/script?network-code=123`             |
| GPT fragment                   | `…/tag/js/gpt.js?network-code=123#slot`                        | `/integrations/gpt/script?network-code=123`             |
| GPT query needs encoding       | `…/tag/js/gpt.js?network-code=123&label=a b`                   | `/integrations/gpt/script?network-code=123&label=a%20b` |
| GPT protocol relative          | `//securepubads.g.doubleclick.net/tag/js/gpt.js`               | `/integrations/gpt/script`                              |
| GPT uppercase                  | `HTTPS://SECUREPUBADS.G.DOUBLECLICK.NET/TAG/JS/GPT.JS`         | `/integrations/gpt/script`                              |
| GPT HTTP port                  | `http://securepubads.g.doubleclick.net:8080/tag/js/gpt.js`     | `/integrations/gpt/script`                              |
| GPT ASCII whitespace           | Same C0 and space padding as "Lockr ASCII whitespace"          | `/integrations/gpt/script`                              |
| GPT backslash authority        | `\\securepubads.g.doubleclick.net/tag/js/gpt.js`               | `/integrations/gpt/script`                              |
| GPT cascade script             | `…/pagead/managed/js/gpt/m202603020101/pubads_impl.js`         | none, owner `gpt`                                       |
| GPT bootstrap lookalike path   | `…/tag/js/gpt.js.map`                                          | none, owner `gpt`                                       |
| Already proxied bootstrap      | `http://localhost:3000/integrations/gpt/script?ref=aim.loc.kr` | none, owner null                                        |
| Relative proxied bootstrap     | `/integrations/gpt/script?ref=cdn.permutive.com/app-web.js`    | none, owner null                                        |

`…` is `https://securepubads.g.doubleclick.net`. The existing "GPT path
mentions Permutive" row stays a GPT-owned cascade row. If the browser and Rust
disagree on the encoding row, the implementation stops and reports it rather
than editing the expectation to fit one side. They agree.

An empty query (`gpt.js?`) maps to `/integrations/gpt/script` without `?`. It
is not a corpus row: jsdom 28 throws when an element's `src` or `href` getter
reads any URL ending in a bare `?`, which the insertion tests depend on. A
Rust `bootstrap_route` test and a TSJS `script.src` test cover it instead.

## Tests

### Rust

In `gpt.rs`:

- A corpus test. For every row, `rewrite` on both `src` and `href` returns
  `Replace(bootstrapRoute)` when the row has one and `Keep` otherwise. The same
  holds when `lol_html` reads the URL from markup.
- The existing matcher and attribute rewriter tests, updated to the new
  `bootstrap_route` matcher and to query preservation, with the empty query
  and the base-dependent shorthand covered directly.
- The `&amp;` round trip and the numeric references described above, through
  `lol_html`.
- `build_script_url` with no query, an empty query, a query added to a bare
  `script_url`, and a query added to a `script_url` that has its own query.
- A handler test: `/integrations/gpt/script?network-code=123` fetches
  `script_url` with the query appended, through the stub HTTP client.

`sdk_url_test_support.rs` helpers take a per-case expected replacement
(`Option<&str>`) instead of one fixed SDK path, so GPT can supply each row's
`bootstrapRoute`. Lockr and Permutive pass their SDK path when they own the row,
which keeps their current assertions.

The `js_asset_proxy.rs` precedence tests keep passing unchanged.

### TSJS

- `url_collision.test.ts`: `expectedSrc` returns the origin plus
  `bootstrapRoute` when the row has one. All other GPT rows keep the
  path-preserving expectation.
- `script_guard.test.ts`, for every row with `bootstrapRoute`: `script.src`,
  `setAttribute('src')`, a dynamically inserted script preload link and
  `document.write` all produce the origin plus `bootstrapRoute`. A separate
  test covers the empty query through `script.src`.
- A seam test: a preload link holding the server output
  `/integrations/gpt/script?network-code=123` and a runtime-inserted script
  assigned the Google URL with the same query end up with equal resolved URLs.

### Browser

A Playwright spec in `crates/trusted-server-integration-tests/browser/tests/nextjs/`
runs against a real Trusted Server with GPT enabled.

The default browser-test config has GPT disabled, and enabling it there would
inject GPT scripts into every other browser test. The spec therefore starts
its own Viceroy from a new app config,
`crates/trusted-server-integration-tests/fixtures/configs/trusted-server.gpt.toml`.
In `beforeAll` it runs the `generate-viceroy-config` binary with
`--app-config`, writes the result to a temporary directory and starts
Viceroy with the existing `startViceroy` helper. The browser-test CI job
already builds that binary, so neither the CI workflow nor
`scripts/integration-tests-browser.sh` changes.

The Next.js fixture gains a route handler,
`app/gpt-bootstrap/[variant]/route.ts`, that returns raw HTML for two
variants. Both preload
`https://securepubads.g.doubleclick.net/tag/js/gpt.js?network-code=123`.

- `static` loads it with `<script async src>`. This is the control.
- `runtime` inserts it with `document.createElement('script')` on
  `DOMContentLoaded`.

Playwright fulfils every `/integrations/gpt/**` request with a small stub
script that counts its runs, and aborts and records any request to
`securepubads.g.doubleclick.net`. For each page the spec asserts:

- exactly one GPT bootstrap request, to
  `/integrations/gpt/script?network-code=123`, and none to
  `/integrations/gpt/tag/js/gpt.js`;
- the stub ran once;
- no request reached the GPT host;
- no console message containing `was preloaded using link preload but not used`
  appears within 4 seconds after `load`.

Before the fix, the runtime page made two requests,
`/integrations/gpt/script` and
`/integrations/gpt/tag/js/gpt.js?network-code=123`, and Chrome logged the
unused-preload warning, which the spec's console listener captured. The static
page made one request and reused the preload, which shows Playwright's request
interception does not affect preload reuse; it failed only because the server
dropped the query. After the fix both pages pass.

## Documentation

- `docs/guide/integrations/gpt.md`: state that the server and the guard both
  map the bootstrap to `/integrations/gpt/script`, that the query is kept and
  forwarded to `script_url`, and that runtime-inserted bootstraps now use
  `script_url`.
- `docs/guide/api-reference.md`: update the GPT route description.
- Module docs in `gpt.rs` and the header comment in `script_guard.ts`.
- `CHANGELOG.md`: a Fixed entry.

## Compatibility

- Pages with a runtime-inserted `gpt.js` now receive it from `script_url`
  instead of the GPT host path. With the default `script_url` the upstream URL
  is the same. Operators who set a custom `script_url` now serve it to these
  pages too, which matches what static tags already get.
- Static tags now keep their bootstrap query, so upstream receives it.
- `/integrations/gpt/tag/js/gpt.js` still works through the cascade proxy.
  Older cached TSJS bundles that still emit it keep loading GPT.
- `rewrite_script = false` behaves as before: the server leaves HTML alone and
  the guard still rewrites at runtime, now to the bootstrap route.

## Out of scope

- JS Asset Proxy entries that map `gpt.js` to another path. The guard does not
  know about them, so a runtime insert still differs from the HTML. Not tracked
  in this change.
- GPT loaded from other Google hosts.
- Decoding character references in HTML attributes, tracked in
  [#1480](https://github.com/IABTechLab/trusted-server/issues/1480).

## Related work

- PR #1460 changes the `gpt.rs` head injector, adds tests at the end of its
  test module, moves the `installGptGuard` call into a new `shim.ts`, and
  edits later sections of `docs/guide/integrations/gpt.md`. It does not touch
  `rewrite`, the routes or `script_guard.ts`. Whichever change lands second
  rebases.
- #1729 and PR #1734 fix a sibling unused-preload bug in the Prebid placeholder.
- #291 tracks proxying every GPT call first party.
