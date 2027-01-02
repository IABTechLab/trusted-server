# GDPR Compliance

Consent signal handling in Trusted Server.

## Overview

Trusted Server reads consent signals from each request, decodes them,
and applies built-in enforcement rules to consent-gated activities
such as EC creation and EID forwarding. The publisher configures how
signals are interpreted: which countries and US states map to each
jurisdiction's rules, how Global Privacy Control is read, how
conflicting signals are resolved, and when stored signals expire.
The per-activity gates and their fail-closed defaults are built in.

## Policy Posture

Trusted Server is technology. It is neutral on policy. Deployers
operate under different laws and policies, and each decides how to
configure the consent surface for their deployment. Trusted Server's
role is to provide the controls and respect them at request time.

## Consent Management

### Consent Validation

Signals are read from the request and evaluated by built-in
per-activity gates.

```rust
// Placeholder example
if !validate_consent(&request, &policy) {
    return reject_activity();
}
```

### Consent Sources

Trusted Server can interoperate with multiple consent signal formats:

- TCF v2 format (the IAB Transparency and Consent Framework encoded string)
- Global Privacy Protocol (GPP)
- Global Privacy Control (GPC) request header
- Publisher-defined custom signals
- First-party consent cookies

References to _TCF v2 format_ on this page refer to the encoded string
schema. The Transparency and Consent Framework as a policy framework
is one option a deployer can elect. It is not the assumed default.

## Implementation

### Checking Consent

```javascript
// Placeholder example
const hasConsent = await trustedServer.checkConsent({
  purposes: ['storage', 'personalization'],
  vendors: [vendor_id],
})
```

### Consent Storage

- Signals are read from the request on every transaction.
- A minimal consent snapshot is stored as EC entry metadata in the KV
  identity graph. Request-time interpretation always uses the live
  request signals.
- Signals are passed through to integrations the publisher has
  configured to receive them.

## Privacy Controls

### User Rights

Where the publisher's regime grants user rights (for example GDPR's
access, erasure, portability, objection), Trusted Server provides the
hooks the publisher uses to honor them at the edge. The shape depends
on the regime and the publisher's implementation.

### Data Minimization

Trusted Server collects only what the publisher has configured:

- EC IDs (subject to the publisher's policy)
- Request metadata used by configured integrations
- No name, email, or account identifier fields supplied by the user

## Configuration

Configure consent handling in the `[consent]` section of
`trusted-server.toml`. The block below is illustrative. See the
[Configuration Reference](/guide/configuration) for the full surface.

```toml
[consent]
mode = "interpreter"           # or "proxy" (forward raw strings without decoding)
max_consent_age_days = 365     # expiration check for dated signals

[consent.gdpr]
applies_in = ["DE", "FR"]      # replaces the default list of codes for GDPR opt-in rules

[consent.us_states]
# Apply US state rules to every US reader, even without a resolved region.
all_states = false
privacy_states = ["CA", "CO"]  # US states mapped to the US state rules

[consent.us_privacy_defaults]
gpc_implies_optout = true      # how the Sec-GPC header is interpreted

[consent.conflict_resolution]
mode = "restrictive"           # or "newest" / "permissive"
```

Each field tunes how signals are interpreted. The per-jurisdiction
gates and their fail-closed defaults are built in.

## Operational Behavior

- Consent checks run before consent-gated activities (EC creation,
  EID forwarding).
- Missing signals fail closed in regulated and unknown jurisdictions.
  When a request carries both a standalone TC string and a GPP EU TCF
  section, they conflict if they disagree on storage (Purpose 1) or on EID
  transmission (Purposes 1 and 4). Resolution of conflicting signals is
  configurable (restrictive, newest, or permissive). An expired string never
  takes part: it is dropped first, so a fresh string always beats it.
- A request with country `US` and a missing or unreadable region uses the
  strict US rules (`UsState("US")`). Without a consent signal, no new EC is
  created. A valid US GPP non-opt-out signal can permit creation; GPC and
  explicit US opt-outs block it. The fallback does not assert a particular
  state, change GDPR applicability, or invent a GPP section ID.
- On Fastly, an empty or malformed subdivision (`?`, `NO REGION`, empty, or
  one that fails the subdivision syntax check) is dropped and the country kept,
  so a US request uses the strict US rules and a GDPR country keeps GDPR.
  Axum's protected CloudFront Geo rejects the whole location for the same
  input, so the jurisdiction is unknown there and EC creation fails closed.
- Readable US regions outside `consent.us_states.privacy_states` retain the
  non-regulated rules. With no geolocation data, jurisdiction remains unknown
  and EC creation fails closed.
- Audit logging records the consent decision per gated activity.
- Regional rules are applied per detected jurisdiction. Set
  `consent.us_states.all_states = true` to apply the US rules to all US readers,
  including those outside `privacy_states` or without a resolved region.
- Non-regulated readers can receive an EC without a signal. A decoded Purpose 1
  refusal, GPC, decoded GPP US opt-out, or US Privacy sale opt-out blocks EC
  creation and expires a held EC there. These explicit refusals also withdraw a
  held EC when jurisdiction is unknown; missing signals alone do not.
- TCF refusals use the effective decoded consent after expiration checks and
  conflict resolution: expired strings are dropped first, then conflict
  resolution chooses between the fresh ones. Proxy mode skips decoding, so
  these decoded refusals cannot be inferred from raw strings in that mode; GPC
  remains directly available.

### Showing that GPC was honored

California requires a business to display whether it processed a reader's
opt-out preference signal as a valid opt-out of sale or sharing
(11 CCR §7025(c)(6)). Trusted Server exposes that decision on each HTML
document it rewrites:

```js
window.tsjs.privacy.gpcHonored // true when Sec-GPC: 1 was honored
```

The value is `true` only when the request sent `Sec-GPC: 1`, its jurisdiction
is a US state (including an unresolved US state), and
`consent.us_privacy_defaults.gpc_implies_optout` is `true`. Otherwise
`window.tsjs.privacy` is left undefined, so check it with optional chaining:

```js
if (window.tsjs?.privacy?.gpcHonored === true) {
  showOptOutHonoredNotice()
}
```

Inline documents set the value at the start of `<head>`. A document served
from a shared template receives it just before `</body>`, so read it after
`DOMContentLoaded`. A document carrying the value is served
`Cache-Control: private, no-store`, so a shared cache cannot replay one
reader's decision to another. A `GET` document request from a reader whose
signal was honored is sent to the origin without its `If-None-Match` and
`If-Modified-Since` headers. The origin then returns a full document that
carries the value, rather than a `304` that would make the browser reuse a copy
stored before the signal was honored. The request keeps any `Range` header,
and other methods keep their preconditions. A non-HTML document, such as a PDF
opened in a tab, cannot be told apart before the origin answers, so its
revalidation also returns the full file rather than a `304`.

Responses Trusted Server does not rewrite carry no value. These include
non-HTML responses, `HEAD`, `204`/`205`, range responses, a `304` to a request
that is not a `GET` document request, unsupported content encodings and an
inline document without a `<head>` element. A document served from a shared
template needs no `<head>`: it receives the value before `</body>`, or at the
end of the document when there is no `</body>`. Non-HTML responses keep the origin's caching policy, so an
image's `304` stays cacheable for a reader whose signal was honored.

The value is an inline script without a nonce, like Trusted Server's other
injected scripts, so a Content Security Policy that blocks inline scripts also
hides it.

The value reports the edge's own handling of GPC: no new Edge Cookie, a held
Edge Cookie withdrawn, no EC disclosure, and a constructed US Privacy opt-out.
Two cases construct no opt-out string, and bidders receive only the signals the
request already carried:

- A request that already carries a US Privacy string keeps that string.
- Consent proxy mode (`consent.mode = "proxy"`) forwards raw signals without
  decoding them.

Check those cases before showing a notice that promises more than the edge
handling.

## Best Practices

1. Configure the consent surface to match the deployer's policy and
   jurisdictional scope.
2. Document the mechanisms used so users, partners, and regulators can
   see what is in effect.
3. Honor withdrawal of consent in the same configuration that
   captured it.
4. Review the configured policy periodically.
5. Retain consent records to the extent required by applicable law and
   the deployer's own policy.

## Next Steps

- [Configuration Reference](/guide/configuration)
- [Edge Cookies](/guide/edge-cookies)
- [Architecture](/guide/architecture)
