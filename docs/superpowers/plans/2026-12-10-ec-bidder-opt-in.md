# EC bidder opt-in implementation plan

Issue #1790. See the [design](../specs/2026-12-10-ec-bidder-opt-in-design.md).

1. Add `Ec::send_to_bidders` in `crates/trusted-server-core/src/settings.rs`
   using the same default and serialization rule as `sliding_refresh`.
   Test omitted, explicit false, true, and invalid TOML. Serialize the
   publication config and load it through the runtime settings parser.
2. Gate `UserInfo::for_auction` in `auction/types.rs` before the existing
   consent check. Pass the setting through `auction/formats.rs` and the
   navigation and page-bids builders in `publisher.rs`. Build the SPA trace
   preview without an EC and use the post-read result at dispatch. Preserve
   the source EC, record reads, and EID resolution.
3. Extend the actual outbound captures in `auction/endpoints.rs` and
   `publisher.rs`. Use a live row and TCF Purposes 1 and 4 across Prebid
   Server, APS, and standard routes with omitted, false, and true settings.
   Require one captured request and check for literal absence or an exact
   value. Keep the row, consent, no-store and trace controls. Assert distinct
   browser and stored EIDs. Exercise the Prebid Server and APS compatibility
   writers in `integrations/prebid.rs` and `integrations/aps.rs`.
4. Extend `verify_identity_gates` in `test_support/identity_conformance.rs`
   with an EC issued by the adapter, separate stored and browser EIDs, and
   default-off and opted-in assertions. Run
   `cargo test-axum --locked identity_gates` and
   `cargo test-fastly --locked identity_gates` with the pinned tools.
5. Document the setting and the upgrade and rollback procedure in the sample
   config, changelog, and operator guides. Describe the Testlight exception.
6. Run native core tests, target-matched adapter tests and lint, and the
   repository verification gates. Review the combined change against the
   issue and design and rerun checks affected by fixes.
