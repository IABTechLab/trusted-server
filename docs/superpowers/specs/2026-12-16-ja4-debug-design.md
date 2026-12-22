# Serve the JA4 diagnostic on every adapter

For #1869, operators need to see the JA4 Trusted Server receives, not an
unverified request header. Keep the existing `GET /_ts/debug/ja4` contract
in one core handler mounted by Fastly, Axum, Cloudflare and Spin.

## Routing and rollout

Reserve the exact GET even when `[debug].ja4_endpoint_enabled` is false
(the default). After configured Basic auth, return the standard local
turned-off 404 with the plain text `This endpoint is turned off`. This
replaces Fastly's empty 404 and the other adapters' JSON 404 for an
unrouted path in the already reserved `/_ts/` namespace. Leave other
methods alone. No new settings, validation or ingress trust changes.

Remove Fastly's pre-assembly response rather than duplicating that shortcut
on other adapters. This makes matching auth rules apply before the flag
(401 without valid credentials), including when Fastly normalizes a URL to
this path. Normal response finalization now applies. A Fastly settings
load failure at startup returns the standard 503 instead of the old 500.
Reusable sandboxes use the app's settings snapshot and count the request
as routed work, so the sandbox probe CLI should allow it. Check existing
auth rules and shared debug flags before upgrading: a true flag now exposes
the diagnostic on Axum, Cloudflare and Spin too.

## Response and privacy

Return the existing seven lines as UTF-8 plain text with `no-store, private`
and the existing `Vary` on User-Agent and the two client hints. Read validated
JA4 from EdgeZero's `ctx.ja4()`, TLS version and cipher from
`ctx.client_info()`, and only the HTTP/2 fingerprint from Trusted Server's
existing Fastly client-info extension. Never fall back to incoming fingerprint
or TLS headers. Report missing or rejected network fields independently as
`unavailable`. Keep `none` for a missing User-Agent and `not sent` for missing
mobile and platform hints.

- Fastly can supply all four network fields.
- Axum can supply JA4 via a configured trusted proxy header.
- Cloudflare and Spin currently expose none of the four.

Neither Axum nor Cloudflare implements `Hooks::manifest()` in Trusted Server.
EdgeZero's protected CloudFront JA4 selection (#1546) and Cloudflare's
direct-ingress TLS and Bot Management JA4 capture require a manifest opt-in.
Do not enable new trust sources to serve a diagnostic.

Enabling this diagnostic exposes the caller's full fingerprint to the caller.
Leave it off outside intentional debugging. The handler does not create an
Edge Cookie, change consent decisions, persist fingerprints or log them.

## Verification

Exercise each adapter router with captured and unavailable JA4 and the flag
off. Use the managed Axum binary with a loopback trusted proxy and synthetic
ingress in Fastly, Cloudflare and Spin router tests. Check the exact body,
headers, spoofed inputs, TLS and Fastly HTTP/2 fields, Basic auth ordering,
the Fastly trace normalization case and the sandbox CLI path classification.
Update the API matrix and endpoint contract, configuration reference, debug
setting comment and browser gate's description of the same ingress sources.

## Review log

- Round 1 (Gemini 4 Neon): distinguished EdgeZero's manifest-gated capabilities
  from the adapters' actual captures. Corrected the reserved-path behavior,
  documented the 404 and startup changes, and specified the docs updates.
- Round 2 (Gemini 4 Neon): no blocking findings in the revised design or
  implementation. Added a direct GET alongside the normalized URL in the
  Fastly auth matrix.
