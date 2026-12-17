# Make forwarding the Edge Cookie to bidders opt-in

Issue #1790.

## Behavior

An eligible Edge Cookie (EC) is currently sent to bidders as OpenRTB
`user.id`. Cookies issued under the same publisher passphrase for the same
IPv4 address or IPv6 /64 share a prefix. A bidder that receives the EC can
use that prefix to group IDs by the network where they were issued.

`[ec].send_to_bidders` defaults to `false`. Publisher navigation, `/_ts/page-bids`
and `/auction` omit the EC from `user.id` with the setting omitted or false.
Enabling the setting requires the same eligibility as before. The EC must
pass request consent, including TCF Purposes 1 and 4 when applicable. If an
EC store is configured, the request also needs a matching live, consented
record. Without a store, an otherwise eligible EC can still be forwarded.

The setting applies only to the bidder `user.id` field. EC creation, cookie
and record operations, EIDs, provider lookups, partner sync and identify,
creative proxying, click redirects, and the EC consent response header keep
their existing rules. Issue #1756 describes a wider consent policy. If that
policy adds an EC send gate, enabled auctions must satisfy it as well.

Testlight is a disabled-by-default development integration with its own
proxy route. When configured and enabled, it requires an accepted `ts-ec`
cookie and replaces upstream `user.id` with its value. The auction setting
does not govern this route, which does not evaluate request consent or read
the EC record. Tying it to the auction opt-in would make the development
fixture depend on a production disclosure setting.

## Design

Apply the flag in `UserInfo::for_auction` before checking bidder identity
consent. Keep the request EC available to its other consumers, including
the store read and the browser and stored EID gates. Prebid Server, APS,
and standard OpenRTB use the selected ID in their wire payload. The OpenRTB
serializer omits the key when the ID is absent. The auction request ID is
generated independently.

Fastly, Axum, Cloudflare, and Spin use the same core settings and auction
handlers. The publisher and page-bids paths can reuse an auction request
built for tracing. The page-bids preview starts without an EC and resolves
the selected EC after the row read, before dispatch. A failed or missing
record read retains the existing omission behavior when there is a store.

## Configuration and rollout

The strict EC settings accept a boolean and omit it from serialized config
when false. A new CLI publishing default settings therefore adds no
unknown key for older readers. Upgrade readers before publishing a blob
with `true`. To roll back, remove the key or set it to false, clear any
environment override or use `--no-env`, and republish with the newer CLI.
Allow the config update to propagate on Fastly before reactivating an older
runtime. Axum loads settings at startup. Remove the key from direct TOML
before running an older CLI or TOML reader. The typed environment override
requires the key to be present as an uncommented TOML leaf.

## Verification

- Parse omitted, false, true, and invalid settings. Verify the serialized
  config omits false and retains true.
- Capture real provider JSON for `/auction`, publisher navigation, and
  page-bids with a live row and consent. Cover Prebid Server explicit bidder
  routing, APS, and standard profiles for omitted, false, and true settings.
  Require the absent key when off and the exact EC only in `user.id` when on.
- Exercise traced page-bids reuse, the enabled no-store path, and existing
  gated cases with the option enabled. Verify distinct eligible stored and
  browser EIDs with the option off. Test the Prebid Server and APS
  compatibility writers separately from the shared production writer.
- Run the shared identity-gates fixture on Fastly and Axum using an issued EC
  and its record, then check wire JSON with both default and opted-in config.

## Review log

- Round 1 (Codex) traced the shared decision, the page-bids trace path,
  and the typed CLI. The design now documents the Testlight exception and
  the order for republishing a compatible blob before rollback.
- Round 2 (Codex) verified handler and profile wiring. The design now
  requires explicit Prebid Server bidder routing in the capture matrix,
  and documents Fastly propagation and Axum startup behavior.
