# Request-signing rotation implementation plan

Follow the [design](../specs/2026-12-28-signing-key-rotation-design.md). Keep Fastly management and introduce explicit operator snapshots in Rust. Use the existing Ed25519 and JSON libraries and the runtime smoke fixtures.

- [x] In core request_signing, reproduce verification after retirement and require active membership. Test with a retained JWK.
- [x] In core settings, secret_resolution and request_signing, test and implement bounded keyring validation, secret isolation and public-only projection.
- [x] In CLI commands/keys, test both transports, lock and atomically replace the private file, and check publication failure recovery.
- [x] In Fastly platform and core rotation, test confirmed absence, lost replies and partial initialization. Refuse inconsistent state and retain ambiguously published keys.
- [x] Load the keyring through prepared Axum secrets and Worker and Spin startup bindings. Exercise real CLI generations through discovery, verification and auction signing.
- [x] Update operator guides. Run adapter tests, lint, formatting and runtime fixtures. Review the complete diff before draft publication.
