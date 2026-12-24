# Posted GPP validation implementation plan

**Goal:** Bound validation on both snapshot routes while preserving acceptance.

**Architecture:** Keep the shared validator in core. Dispatch TCF sections to
a private bit reader. Use the native Axum fixture to exercise full routes.

**Tech stack:** Rust, iab_gpp 0.1.2, Axum, Viceroy.

1. Add a native regression in the Axum native_ec suite using a test-only
   core validator entry point. Run a filtered child with a two-second
   deadline and a 64 MiB peak resident memory check on Linux and macOS.
   Require actual child execution. Exercise the validator, EC POST and
   consent POST in separate children. Cover all eight integer range fields
   across sections 1, 2 and 5 with 8,192-byte GPP strings. Repeat all five
   EU v2 fields with valid 4,096-byte sections. Check the layout of all
   13 inputs against the dependency using small vendor IDs. Check success, oversized EU v2
   rejection and local handling. Demonstrate failure before the change.
2. In core consent/gpp, compare small cases with the old validator, including
   bitfields, overlapping ranges, truncation, invalid language, optional
   segments, restrictions, padding and mixed sections. Keep large cases away
   from the expanding reference decoder.
3. Implement structural validation in consent/gpp, retaining the local EU v2
   check. Run the budget regression and compatibility suite. Review the
   combined changes against the pinned decoder and both route consumers.
4. Run formatting, target-matched tests and lint, then reconcile remaining
   repository gates and the dependency on #1875 before handoff.
