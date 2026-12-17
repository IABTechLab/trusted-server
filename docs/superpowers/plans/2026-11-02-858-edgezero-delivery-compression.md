# Trusted Server delivery compression: implementation and verification

[Issue #858](https://github.com/IABTechLab/trusted-server/issues/858) ·
[Draft #884](https://github.com/IABTechLab/trusted-server/pull/884) ·
[Target design](../specs/2026-10-29-858-ssat-delivery-compression-offload-design.md)

## Implementation

- Classify all origin `Content-Encoding` fields before selecting a decoder.
  Relay opaque representations without rewriting, relabeling or storing them.
- Read the adapter capability and negotiate for this reader before changing
  the origin request. Choose delivery independently of the origin decoder.
  Keep guest encoding for failed negotiation, deflate or unavailable support.
- Carry the selected output through buffered and lazy finalizers, including
  ordered EOF replacement, unchanged output and the auction seam. Mark only
  installed identity output; let the existing Fastly sender finalize headers.
- Exercise normal and fallback assembly and warm readers with different
  eligibility and preferences. Templates stay identity and reader-neutral.
- Check the local Fastly HTTP response for the hint, variation, privacy and
  absence of stale coding and length. Other runtime cases must not add a hint.

Reproduce locally with the repository toolchain:

```sh
cargo test --locked -p trusted-server-core --lib -- \
  opaque_origin_codings single_supported_origin_coding delivery_offload identity_delivery \
  template_fallback_and_hit one_identity_template esi_reader_encoding
cargo test-fastly
cargo test-fastly-reuse
./scripts/async-html-finalization-local-test.sh axum --auction
./scripts/async-html-finalization-local-test.sh fastly --release --auction
```

## Dependency and release gates

The temporary [EdgeZero #452 revision](https://github.com/IABTechLab/edgezero/commit/a4fb5dc4d9f997b48dd53114dfb0471cd125f3ee)
includes the required stores and managed Fastly egress. The earlier draft pin
did not. All eight workspace declarations and ten lock sources must move
together. Do not restore the old custom sender.

Before merge, verify a merged release contains the checked identity contract
and managed egress behavior. Replace the test revision with that release and
rerun the consumer gates, including adapter parity, reusable sandboxes, the
local runtime cases and repository CI.

## Live evidence still needed

After separate staging approval, compare baseline and candidate at matching
origin and service settings. Record revision, service version, page, request
preferences and confirmed inline/miss/hit state. For each, record guest vCPU,
TTFB, origin and browser transfer bytes, wire encoding, decoded HTML equivalence
and privacy. Test progressive delivery, shielding/service chaining and actual
reader negotiation (absent, identity-only, gzip, Brotli, deflate, identity
refused and unacceptable preferences). A local hint is not a wire result.

The [previous validation record](https://github.com/IABTechLab/trusted-server/blob/85a9b9184a67a9c827be9b59ead95a801fb07faf/docs/superpowers/plans/2026-11-02-858-edgezero-delivery-compression.md)
covers the superseded integration, not these changes.
