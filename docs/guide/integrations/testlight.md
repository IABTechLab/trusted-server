# Testlight Integration

Testlight is a disabled-by-default development integration for exercising the
proxy and HTML-rewrite seams. Enabling it requires a valid upstream endpoint.

## Auction proxy

`POST /integrations/testlight/auction` accepts a bounded JSON body. The
request must carry an accepted `ts-ec` cookie. Testlight replaces `user.id`
with that cookie's value while preserving unknown JSON fields, then sends the
request upstream as JSON. The registry removes the internal EC header before
dispatch.

Enabling Testlight enables this forwarding even when `[ec].send_to_bidders`
is `false`. This development route forwards the cookie value without checking
request consent or reading an EC record.

The upstream response remains status- and header-preserving except for
`Content-Length`, which is removed after bounded collection. A JSON object is
re-serialized and receives `application/json`; other bodies, including JSON
arrays and scalars, are returned unchanged without claiming a JSON content
type.

## Script rewrite

When `rewrite_scripts = true`, `src` and `href` values containing
`testlight.js` are replaced with `shim_src`. Other attributes and values
are unchanged. The default shim source is the registry-free unified `tsjs`
path because Testlight is an immediate bundled module.

This integration is for controlled development validation, not a production
auction provider. See [Configuration](/guide/configuration#testlight-integration)
for exact fields and [Integration Guide](/guide/integration-guide) for the
underlying extension seams.
