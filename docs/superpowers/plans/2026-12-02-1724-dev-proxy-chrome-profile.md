# Kept Chrome profile and DevTools port implementation record

[Issue #1724](https://github.com/IABTechLab/trusted-server/issues/1724) ·
[Design and review log](../specs/2026-12-02-1724-dev-proxy-chrome-profile-design.md) ·
[Operator guide](../../guide/ts-dev-proxy.md#keep-a-chrome-profile-and-attach-automation)

## Implementation sequence

1. Resolve the independent directory and port flags in `proxy/config.rs`.
   Box `DevCommand::Proxy` to avoid growing the command enum.
2. Check the effective profile and port before startup. Verify ownership
   and readiness in `proxy/browser.rs` and `proxy/server.rs`. Keep cleanup
   for launch errors and interrupts together in `proxy/mod.rs`.
3. Exercise the real CLI with fake Linux launchers in `tests/proxy_cli.rs`,
   then verify cookie persistence and CDP against an isolated real browser.
4. Publish the workflow, risks and troubleshooting in the guide and changelog.

## Repeatable checks

From the repository root on Linux:

```bash
cargo test_cli_linux commands::dev::proxy
cargo test_cli_linux --test proxy_cli
cargo build_cli_linux
node scripts/test-linux-dev-proxy-launch.mjs --browser chromium
```

The Node proof requires a display, native Chrome or Chromium, `certutil`
and the repository's Node version. It uses a disposable HOME, CA and NSS
database. It checks the announced endpoint against `/json/version`, raw CDP,
profile contention, cookie persistence across relaunch, fixed and automatic
ports, proxy-only SIGINT and recovery after a real browser crash.

For handoff, run `./scripts/test-cli.sh`, host CLI Clippy, formatting, domain
lint and the docs checks. Record revision-specific results on
[PR #1728](https://github.com/IABTechLab/trusted-server/pull/1728).

## Evidence and limits

Earlier headed runs used Chromium 155.0.8059.84 and Google Chrome
158.0.8127.36. Subsequent Linux checks used isolated headless Chromium,
including a separate profile-only launch with a recycled PID and Playwright
`connectOverCDP`. A local fixture demonstrates persistent cookies, not that
a publisher will accept a prior challenge solution.

Manual validation still requires a managed macOS host for the forced
preference case and an authorized publisher session for the live challenge,
relaunch and DevTools MCP workflow. Keep publisher names and cookies out of
the repository and PR.
