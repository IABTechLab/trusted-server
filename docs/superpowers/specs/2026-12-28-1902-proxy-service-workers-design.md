# Keep proxy and asset scripts out of service worker registrations

## Contract

For #1902, refuse service worker script requests on the enabled signed
`GET /first-party/proxy` route on every adapter and on Fastly's configured
`proxy.asset_routes` fallback (GET and HEAD). A script on the publisher
origin can otherwise register under its own directory even if the browser
never receives a wider scope. Removing the scope header alone is insufficient.

Treat either `Service-Worker: script` or `Sec-Fetch-Dest: serviceworker`
as sufficient. Check repeated and combined values case-insensitively.
Return a private, non-storable 403 before request filters or target I/O,
including S3 preflight. Preserve authentication, disabled-route handling,
named routes, dynamic TSJS and integration precedence. Leave publisher
service workers, ordinary scripts and dedicated workers alone.

## Response and cache behavior

Mark protected responses internally, including errors. Remove every
`Service-Worker-Allowed` value from those responses and vary reusable
responses by both request fields, retaining existing variation and wildcard
semantics. Apply the policy after operator overrides and again after Fastly
filter effects. Keep unrelated integration proxies outside the policy even
when they share header cleanup code. Preserve existing asset cache lifetimes
and private response protections.

Extra cache variants are preferable to disabling ordinary asset caching.
Operators should purge older cached responses on rollout and ensure forwarding
of both fields and support for Vary. This change cannot revoke existing
registrations or recognize a request stripped of both signals.

## Verification

Use valid signed and configured URLs with a counting upstream. Ordinary
requests must reach it and return recognizable script bytes. Each worker
signal alone must yield a refusal with no new call. Cover S3 preflight,
header overrides, filter short circuits, error responses, preserved cache variation, and a publisher
control. Exercise the actual local server with a browser after loading an
ordinary script at the same URL, with a working publisher registration as a
control. Run the adapter suites and check final headers on the wire.

## Review log

- Round 1 checked route precedence and finalization. Added explicit coverage
  of responses returned by a filter before dispatch.
- Round 2 checked the revised contract against adapter routing, cache policy
  and final response handling. No further changes were needed.
