# trusted-server-js

Rust wrapper and TypeScript build for Trusted Server's browser runtime.

The build script discovers the checked TypeScript entries, invokes the Node
build, and embeds the resulting IIFE bundles in Rust. The Rust API returns
individual bundles, deterministic concatenations, and content hashes used by
adapter responses. Browser behavior lives under `lib/src`. Cargo builds the
bundles into a private directory under its `OUT_DIR` and fails if any expected
bundle is missing or empty; the `dist` directory is written only by a manual
`npm run build` (for browser tests) and is never embedded unless you pass it
explicitly through `TSJS_PREBUILT_DIR`. The external Prebid.js artifact is
built separately and is not the deferred Trusted Server Prebid shim.

The build script requires the Node.js version pinned as `nodejs` in the
repository's `.tool-versions` and fails on any other version. Set
`TSJS_ALLOW_NODE_VERSION_MISMATCH=1` to build with another version anyway; the
mismatch is then reported as a warning. The bundler also fails if the `node`
that `npm run build` resolves is not the version the build script checked.
`TSJS_PREBUILT_DIR` skips the Node
build and the check.

Run the JavaScript checks from `crates/trusted-server-js/lib`:

```bash
npm ci
npm run lint
npx vitest run
npm run format
npm run build
```

Rust target checks include this crate through `cargo test-fastly`. See
[Trusted Server JavaScript](../../docs/guide/tsjs.md) for the 12 integration
entries, 13 emitted bundles, and immediate, deferred, and standalone loading
modes.
