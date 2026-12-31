# Auction provider mTLS on Cloudflare Workers

Issue #1769 extends the auction provider contract from #1667 to Cloudflare.
A publisher can require its Worker to authenticate to an OpenRTB bidder and
rotate the certificate while continuing to send auctions to other bidders.

## Request and configuration

Reuse the existing provider `mtls` flag, HTTPS validation and deployment-wide
`[auction] mtls_slot` selection. Core already attaches the selected
`auction-providers-blue` or `auction-providers-green` identity to an opted-in
request. Blue is the default. Ordinary providers use the ordinary fetch path.

Pin the workspace EdgeZero dependency to the revision of edgezero#571 tested
with the application (`d831254720e03843626df6b240cb5f90301f8759`, which includes v1.1.0).
Implement the Worker's manifest hook using the same baked Trusted Server
manifest as Fastly. Let the Cloudflare adapter construct the auction plan
with mTLS providers enabled. Keep its existing EC identity provider checks.
Make CLI target validation support auction certificates independently of EC
identity providers on both config push and diff. Keep the existing capability
combinations for Fastly, Axum, Spin and unknown targets.

EdgeZero resolves the chosen Wrangler fetcher and checks its allowed hosts
on each hop. Keep private keys out of Trusted Server configuration. Document
the per-slot Wrangler certificate bindings
`EDGEZERO_MTLS_CERT_AUCTION_PROVIDERS_BLUE` and
`EDGEZERO_MTLS_CERT_AUCTION_PROVIDERS_GREEN`, and their corresponding
`EDGEZERO_MTLS_HOSTS_` variables. Use one permitted HTTPS origin per line.
A missing binding or denied destination must fail the affected provider
without retrying anonymously. Preserve ordinary auction failure handling.

## Operator rollout

Deploy the supporting Worker version and provision the active slot before
enabling a provider. Provision the idle slot with its own certificate and
host list before switching the auction setting. Keep the previous slot
provisioned until the new selection has propagated and auctions succeed.
Roll back by selecting the previous slot. Clear the provider flag before
returning to a Worker version that rejects the setting.

Extend the auction provider mTLS guide with Wrangler upload, binding and
deployment steps. Send an auction to a known bidder, confirm its bid in the
response and match the peer certificate observed by that bidder to the
active slot. Repeat after switching slots. Use an origin that supports the
Workers mTLS binding and document the upstream limitation on Cloudflare-proxied
destinations. Update the configuration, auction orchestration and error
references and manifest comments to describe the new adapter support.

## Verification

- Validate startup and CLI policy for an HTTPS mTLS bidder, an HTTP mTLS
  bidder and an enabled EC identity provider. Cover both config commands.
- Run the production Worker auction route in a local Worker runtime against
  a TLS bidder. Bind two distinct client identities to the same destination.
  Require the origin to observe the expected peer certificate for each slot
  and require its identifiable bid in the auction output.
- Include a plain bidder that observes no certificate. Remove the selected
  binding and separately deny the destination, then require the healthy
  bidder's bid and zero TCP connections on the affected bidder's fresh TLS
  listener. Count each accept before TLS negotiation so an anonymous retry
  rejected during the handshake would still fail the test.
  Distinguish this from an auction that silently drops every request.
- Keep fixture keys ephemeral and local. Document local runtime setup and
  distinguish it from hosted verification using managed Wrangler bindings.

## Review log

- Round 1 (Codex): added operator steps to correlate an auction bid with the
  certificate observed before and after rotation. Included the affected
  reference guides and manifest comments.
- Round 2 (Codex): changed the negative control to count TCP connections
  before the TLS handshake. HTTP request counts alone would miss an
  anonymous retry rejected by the bidder during TLS negotiation.
- Round 3 (Codex): confirmed the revised listener detects an attempted retry
  and the healthy bidder verifies continued auction processing. No blocking
  findings remained.
