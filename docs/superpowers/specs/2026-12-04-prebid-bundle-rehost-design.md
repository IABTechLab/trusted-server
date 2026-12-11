# Rehost publisher Prebid bundles

- Date: 2026-12-04
- Status: Draft
- Rebased on `origin/main` at `d929b01fb`

## Decision

`ts prebid client` will take an existing, compiled publisher Prebid.js file and prepend a TS installer. It won't upload the file or edit deployment config. The operator uploads the combined file and points the existing first-party bundle route at it. There is no module list to reconstruct, no package version for TS to choose and no bidder pruning. The publisher's bytes, including any custom modules, stay intact.

This is a hard cutover. Remove TS's npm generator and `[integrations.prebid.bundle]`, rather than supporting two ways to build and serve the browser bundle. An operator upgrading TS must switch to a newly packaged artifact. PBS commands and routing stay in place. Remove the deleted module lists from `ts prebid server inspect` text and JSON; they no longer describe the deployed browser artifact.

Fastly, Cloudflare, Spin and Axum use the same core configuration, Prebid registration, HTML rewrite and bundle route. The cutover applies to all four. The packager runs in the operator CLI, not in an adapter. Adapter parity checks exercise shared dispatch behavior, not the enabled Prebid bundle route on each platform.

Today the module map only admits bidder, User ID and analytics modules. Expanding it would still leave TS responsible for knowing what publishers ship. Rehosting also works for private modules that cannot be recovered from upstream npm. An install-only shim prepended to a real Prebid 10.29.0 bundle routed an owned bidder through `/auction` while native bidders and private analytics kept working. An appended shim missed the first auction when Prebid drained its queue synchronously. A subsequent local Axum test exercised the actual TS rewrite, first-party bundle route and consent-gated `/auction` at the publisher hostname through `ts dev proxy`. A captured homepage loaded the bundle but did not run a publisher auction with outside dependencies blocked. The experiment proves the mechanism, not site parity or compatibility with arbitrary publisher builds.

## Build and request flow

```mermaid
flowchart TD
    A[Operator supplies a local publisher Prebid file] --> B[ts prebid client prepends the release's installer]
    B --> C[Operator uploads hashed JS and deploys URL, SHA-256 and SRI]
    C --> D[TS suppresses the original script and injects browser config and one deferred script]
    D --> E[Prelude puts the installer first in pbjs.que]
    E --> F[Publisher bytes load modules and process the queue]
    F --> G{Injected mode}
    G -->|Auction| H[Register trustedServer and wrap requestBids]
    H --> I{Auction enabled?}
    I -->|Yes| J[Fold owned bids into trustedServer and send them to /auction]
    I -->|No| K[Remove trustedServer bids and send no /auction request]
    J --> L[Unowned bids stay native]
    K --> M[Other bids stay native]
    G -->|Identity| N[Install mirror merge and native ID capture only]
    N --> O[Publisher bidders and GPT refresh stay unchanged]
```

### CLI and artifact

```sh
ts prebid client --from-bundle ./publisher-prebid.min.js --out ./dist/prebid
```

- `--from-bundle` is required. The input is a readable, nonempty local classic JavaScript file, not a URL, archive or directory. The CLI treats it as bytes. It does not run the input, infer module meaning from a banner, fetch dependencies, invoke npm or modify the input. Classic script compatibility is verified in a browser, not by matching minified source.
- Use the shim already built with the TS release. The CLI can depend directly on `trusted-server-js` and use `module_bundle("prebid")`; `trusted-server-core` already embeds these TSJS assets. Reuse that one build and the `TSJS_PREBUILT_DIR` path. Node and Vite remain TS build tools, not requirements for running the installed CLI.
- Output `trusted-prebid-<sha256>.js` and `manifest.json` in `--out`, defaulting to `dist/prebid`. The byte layout is a complete, statement-terminated TS prelude followed by the exact input bytes. Inline the installer as normal code inside the queued function, with a newline before closing the function. Do not use `eval`. The same publisher bytes and TS build must produce identical output. Repackaging an already packaged TS file is an operator error, not a supported input.
- The disk manifest records `schemaVersion: 2`, `rehostProtocolVersion: 1`, `tsGitVersion` from the compiled-in `TS_GIT_VERSION` or `null`, `publisherSha256`, `shimSha256`, `filename`, `sha256` and `sri`. `sha256` and `sha384-…` SRI are over the combined artifact. There is no module inventory, local path, timestamp or guessed publisher version in the manifest. Write the immutable artifact before publishing the manifest, using atomic file replacement. Emit the digest and SRI for deployment.
- Drop `--config` and the automatic TOML metadata patch. The URL is unknown until upload. Keeping the command artifact-only avoids writing new hashes beside a stale URL. Operators set `external_bundle_url`, `external_bundle_sha256` and `external_bundle_sri` together after upload. No upload, config push or remote-fetch option.

### Browser contract

Support one `window.pbjs` classic-script build on the managed page. The build must preserve the existing `pbjs` queue, load its required modules and drain `pbjs.que` before the publisher's first auction. A normal Gulp distribution does this. The artifact must be UTF-8 and safe to concatenate after a statement. Preserving the original bytes does not preserve top-level directives such as `"use strict"`: the prelude ends the directive prologue. Builds that rely on top-level directives or a hashbang are out of scope, as are module files, alternate globals, manual queue builds with no caller, and auctions that start before queue processing. A publisher can still ship page-specific dependencies, but must qualify those assets at the new first-party location and under its CSP. TS does not mirror arbitrary chunks or rewrite their URL references.

The prepended code puts a callback at the front of `pbjs.que`. The callback evaluates the installer against the live Prebid instance. TS never calls `processQueue()` in this mode. The server registers this integration with `.without_js()` so the packager can still use the embedded shim but the HTML registry cannot serve it separately or include it in synchronous TSJS. Removing only `.with_deferred_js()` would move it into the synchronous bundle. Keep core TSJS synchronous and ahead of execution of the single deferred Prebid script. Keep the injected browser config and SRI. Keep pattern handling for both HTML removal and late requests to the original path, which get no-op JS. Do not load a second Prebid build as fallback.

Check `window.pbjs.libLoaded` in the prelude, before enqueuing. If another build ran first, diagnose it there and don't install into that instance. The publisher's duplicate-load protection can skip the entire second Prebid core, so a warning inside our queued callback would never run. Also diagnose a queue that cannot be prepended to; don't throw before the original script can run. Check late or dynamic publisher loaders during qualification.

Use an explicit rehost protocol version shared by the Rust packager and server. It covers both the injected browser config and the `window.tsjs` interfaces used by the shim. The server announces the protocol and its compiled-in Git version; the prelude supplies the packager's Git version. Warn when both Git versions are known and differ. This is a release diagnostic, not a gate on platform-dependent shim bytes. The queued callback checks the protocol and required APIs before it changes Prebid. If they are missing or incompatible, it reports and declines installation without blocking the publisher queue. On a compatible page it installs the server-selected mode once and reports readiness only after that mode's setup completes. Do not promise native fallback after a partial install or on an `/auction` failure. A failed script fetch or SRI mismatch prevents the combined file from running at all.

In auction mode, register `trustedServer` and preserve the auction plan, first-impression and refresh handling, and bid/response conversion. When `auctionEnabled` is absent or true, fold only TS-owned bidder codes into `trustedServer`; all other entries remain native. When it is false, remove `trustedServer` bids before folding and send no `/auction` request, even if a publisher alias reaches the adapter.

In identity mode, merge the server EID mirror into request-local first-party data when Prebid admits the auction, deduplicate at bidder delivery, and capture native IDs for server ingestion even without an auction. Do not register `trustedServer`, change publisher bidders, or wrap GPT refresh. In both modes, preserve the original hook methods on `requestBids` (`before`, `after`, `getHooks`, `removeAll`), including hooks a publisher registers after installation.

### Identity and diagnostics

Remove the generated module manifest and its bidder/analytics projections. Before TS modifies consent config or seeds any managed entry, check `pbjs.installedModules` for `userId`, the provider stem from the existing TS registry, `consentManagementTcf` and `tcfControl`. Check any other consent module the managed path explicitly relies on, such as `consentManagementGpp` for a GPP path. If the installed list or requirements cannot be verified, report it and leave the affected entry out of TS-managed setup. Preserve CMP readiness and enforcement for eligible entries. Do not turn that check into a filter for publisher-owned User ID configuration.

Keep `installUserIdModules()` for managed config and consent-gated seeding, including the load retry. Remove only the generator-era sync preset, which enabled syncs for all bidders and reset publisher filters and delays. Keep the publisher's `userSync` policy; the managed merge may add or update only the verified TS-owned `userIds` entries. Do not add sync policy to the packager.

Keep the useful diagnostic about known configured User ID providers, now based on the installed inventory. Do not infer native bidder codes from filename suffixes or use `installedModules` as a bidder registration map. Keep the server's ownership conflict validation; prove native adapter coverage in the deployment browser check. Publisher analytics, RTD and other modules still use the publisher's own runtime config.

## Cutover and rollback

1. Remove `[integrations.prebid.bundle]` from the deploy config. Enabling Prebid now requires the combined artifact URL, SHA-256 and SRI. Retain the existing HTTPS/host allowlist and content-addressed first-party route. Format validation and browser SRI are not a claim that the serving route verifies every proxied byte.
2. Use the new server's matching `ts` release to package the approved publisher file. Upload under the new digest and verify the artifact; don't overwrite the old URL. Stage the new server, URL, SHA-256 and SRI on an isolated config store. Expire or purge transformed HTML that references the old digest during the switch. Keeping the old object in storage does not help if the first-party handler rejects its `?v=` on a cache miss.
3. On a shared config store, **do not deploy the new binary against the old config**. The old build table fails strict validation and can take down all routes. A config push and deploy are not atomic on Fastly. If the platform cannot switch a verified server/config pair together, first push a temporary config with the Prebid integration removed. Validate it with both releases and verify the original publisher script is restored. Then deploy the new server, check health, and push the final enabled config with the new artifact tuple. Use a controlled maintenance window or isolated store if the temporary state is not safe for the publisher.
4. Roll back in reverse through the config without Prebid: remove the integration, restore and check the previous binary, then restore its matching old config and asset. Never restore the removed table against the new binary. Neither mismatched server/artifact pair is supported. Repackage from the original publisher file when it or the TS installer changes. A bundle packaged against the pre-rebase draft also announces protocol 1 but ignores identity mode and the auction switch. Rebuild it using the matching CLI; the Git version warning does not block those older bytes. Bump the protocol version for incompatible changes to server config or shared TSJS interfaces.

Install only publisher code approved for that origin. The digest identifies the exact input reviewed; it does not establish that the code is trustworthy. The combined SRI does not cover scripts fetched later. Preserve the prior decisions in the [first-party proxy design](2026-05-28-external-prebid-first-party-proxy-design.md). This supersedes the build and shim-delivery portions of the [CLI design](2026-06-17-prebid-bundle-cli-design.md) and [module-map design](2026-08-28-prebid-bundle-module-map-design.md). The additional rollout coupling is deliberate; [#1029](https://github.com/IABTechLab/trusted-server/issues/1029) explains why it needs an explicit deployment contract.

## Acceptance and exclusions

- Chromium loads the CLI-packaged fixture with synchronous queue draining. The first and repeat auctions each reach TS once for owned demand and use a native adapter for unowned demand. Changing the artifact bytes must fail SRI. Exercise identity mode and the auction switch with the same packaged artifact. The JSDOM artifact tests exercise both queue timings, retained analytics, an already-loaded Prebid instance, a queue that cannot be modified, and missing or mismatched protocol. Tests may use npm to prepare fictional publisher input; the CLI does not.
- An Axum and dev-proxy smoke verifies injection, the first-party artifact's exact bytes, the original-path no-op and upstream bidder routing. Before production, qualify the actual publisher's first auction and refresh with its CMP and loader. A synthetic consent fixture does not prove that setup.
- No change to floor forwarding [#1742](https://github.com/IABTechLab/trusted-server/issues/1742), the auction EID wire contract [#1668](https://github.com/IABTechLab/trusted-server/issues/1668), RTD context, provider selection, or creative handling. Preserve main's collection of User ID Module EIDs and configured `ortb2.user.ext.eids` for `/auction` and auction-mode `ts-eids` sync. Identity mode captures native EIDs only; configured EIDs remain under publisher control. Bundling a module still does not make `/auction` carry new fields. No automated discovery, remote build service, bundled dependency mirroring or generic passthrough mode.

## Review log

- Round 1 (Opus 5.5 via Claude bridge): clarified the shared-store cutover and rollback, single installer delivery, queue timing, consent prerequisites and publisher hook and user-sync behavior. Added release diagnostics and missing fixture coverage to the plan.
- Round 2 (Codex via Herdr): found that a non-extensible queue could prevent the publisher script from executing. Added a guarded enqueue and a regression test. Clarified what adapter parity, JSDOM and Chromium each verify. No other blocker found.
