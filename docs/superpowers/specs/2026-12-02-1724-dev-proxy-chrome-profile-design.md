# Kept Chrome profile and DevTools port for `ts dev proxy --launch`

## Intent and scope

Implement [#1724](https://github.com/IABTechLab/trusted-server/issues/1724).
`ts dev proxy --launch chrome` starts Chrome in a temporary profile with no
remote debugging port. On publisher sites behind bot protection, every launch
meets a fresh challenge, and no script or agent can attach to the window a
human has cleared.

Add two Chrome options. One keeps a named user data directory across launches.
The other exposes the DevTools endpoint on loopback. A human solves the
challenge once in the kept profile, then Playwright `connectOverCDP` or the
Chrome DevTools MCP attaches to the same browser.

This design was agreed on 2026-12-02, with the following changes from the issue:

- The path flag is `--chrome-user-data-dir`, not `--chrome-profile`. In Chrome,
  a profile is a subdirectory such as `Default` inside the user data directory,
  selected with `--profile-directory`. Playwright and the DevTools MCP both call
  the whole directory `userDataDir`.
- Every Chrome launch failure is fatal when either new option is set, not only
  a profile that is already in use.

The design builds on §9 of the
[`ts dev proxy` design](2026-06-22-ts-dev-proxy-design.md). Firefox, Safari,
certificate handling, and launches without the new options are unchanged.

## Startup contract

See the [operator guide](../../guide/ts-dev-proxy.md#keep-a-chrome-profile-and-attach-automation)
for flags, output and attach examples. Either option requires one Chrome launch
(`--launch all` qualifies), and neither is valid on a CA subcommand. Without
them, Chrome keeps its temporary profile, automatic first navigation and
warning-only launch errors.

```mermaid
flowchart TD
    Validate[Resolve options and paths] --> Preflight[Check policy, directory, lock and port]
    Preflight --> Serve[Recover Safari state, load CA, bind and serve]
    Serve --> Spawn[Recheck policy and kept directory, then spawn Chrome]
    Spawn --> Lock{Fresh local lock names child?}
    Lock -->|Yes| Debug{Debugging requested?}
    Debug -->|Yes| Endpoint[Child announces matching loopback endpoint]
    Debug -->|No| Navigation[Unique startup GET returns 204]
    Endpoint --> Ready[Print launch details and reap in background]
    Navigation --> Ready
    Lock -->|No| Wait[Keep waiting while child runs]
    Wait --> Lock
    Spawn -->|Startup fails or is interrupted| Stop[Stop pending child, restore Safari, stop proxy and drain]
```

### Profile identity

Chrome 136+ ignores remote debugging on its default directory. More
importantly, opening an everyday profile through a MITM proxy could expose
real cookies. Protect the native Chrome channels, Chrome for Testing and
Chromium regardless of which launcher is discovered.

- On Linux, check `~/.config` and Chrome's configuration roots, including
  relative paths and lowercase environment fallbacks. An empty
  `CHROME_CONFIG_HOME` means the current directory; an empty
  `XDG_CONFIG_HOME` falls back to the normal default.
- On macOS, check the native directories under Application Support. Refuse
  a forced `com.google.Chrome` string preference for `UserDataDir` because
  it overrides the command line. Use Core Foundation, not raw plist files.
- Resolve aliases before creation where possible. Create missing directories
  with mode `0700`, leaving existing permissions unchanged. Canonicalize
  again: creating a missing component can change where `..` leads. Reject a
  canonical path ending in ASCII whitespace because Chromium trims the
  argument before parsing it. Launch with the checked native path.
- Reject unreadable or malformed `SingletonLock` entries, other hosts and
  live local Chrome owners. A recycled PID can name a different executable;
  treat an inaccessible executable as potentially busy. Leave stale locks
  to Chrome. Never signal a PID read from a lock.

### Startup evidence

Preflight runs before Safari recovery, CA loading or bind. A fixed debugging
port must differ from the listen port and pass a loopback bind check. The
check cannot reserve the port. Likewise, rechecking a kept profile just
before spawn cannot prevent a concurrent launch winning the race. Never
pass a publisher URL to a kept profile: Chrome could forward it to that
other, unproxied instance.

For up to 60 seconds, check cancellation and child exit before readiness.
Require a lock in the expected directory naming this host and the spawned
PID. A pre-existing stale symlink must have changed identity or change time,
even if its target already named the new PID. A lock alone is too early:
Chrome can still fail during initialization.

- **Debugging:** require the child's own loopback DevTools announcement,
  matching the requested port unless it was zero. Fixed ports do not write
  `DevToolsActivePort`. Withhold unverified endpoints and drain other
  diagnostics separately so a blocked sink cannot stall discovery. Do not
  widen the debugging address or WebSocket origin policy.
- **Kept directory only:** Chrome requests a per-launch UUID path on the
  running proxy over plain HTTP. Return 204 without a redirect. Reject
  listen ports Chromium blocks for this navigation. This mode neither
  enables debugging nor requires a reachable publisher.

### Shutdown

Subscribe to SIGINT before strict launch and keep the subscription through
serving. An interrupt stops dispatching browsers and cancels any pending
Chrome wait. On a failed or cancelled wait, kill and reap only the spawned
child. Allow in-flight browser setup to finish before restoring Safari's
system proxy, stopping the accept loop and draining upstream connections.
An interrupt exits successfully; a launch error exits non-zero.

The proxy does not terminate a ready Chrome. Signalling only the proxy
can leave Chrome running; terminal Ctrl-C can also reach Chrome in the
foreground process group. The proxy never deletes a kept directory.
Temporary profile cleanup when the proxy exits first is tracked in
[#1725](https://github.com/IABTechLab/trusted-server/issues/1725).

## Verification

See the [implementation record](../plans/2026-12-02-1724-dev-proxy-chrome-profile.md)
for the checks and remaining manual validation.

## Review log

- Round 1, independent Pi review on `openai-codex/gpt-6.2-sol` of the spec, plan
  and implementation against source, 2026-12-02. Found that Chrome writes
  `DevToolsActivePort` only for port `0`, confirmed against Chromium 155 and 158
  source and a local headless run, so a fixed debug port never finished startup.
  Also found a `..` path that escaped the default-directory check, unnoticed
  startup exits for profile-only launches, readiness that another Chrome could
  satisfy, Ctrl-C skipping cleanup during the wait, and a proof fixture that
  could pass without cookie persistence. All were fixed. The spec now describes
  readiness from the spawned process, the default check after directory
  creation, and Ctrl-C during launch.
- Round 2, independent Pi correctness, architecture, code-smell and style
  reviews of PR #1728 at `133d978b3`. macOS CI failed on Linux-only test
  helpers. The review also found profile-identity, default-directory,
  concurrent navigation, SIGINT, and stderr backpressure issues, plus gaps
  in validation and the Linux proof. The fixes require lock ownership for
  every strict launch, decline managed overrides, omit the initial URL for
  kept profiles, and keep one signal listener across strict launch and
  serving. Linux CLI tests and the headless Chromium fixture passed.
  The managed macOS path was not exercised locally.
- Follow-up on the combined changes: a fake Chrome acquired the lock, exited
  with status 3, and left the proxy serving. The regression now passes with
  the startup request. Linux Chromium also passed profile-only startup with
  a recycled PID, CDP attach, cookie persistence and recovery from a real
  stale lock. The proof signals only its own child, not a PID read from disk.
- Self-review: reject Chrome-trimmed canonical paths, cover Linux environment
  fallbacks and refuse blocked startup ports. Distinguish proxy-only SIGINT
  from terminal Ctrl-C. The Linux proof now owns a private process group for
  each proxy so failed CDP handshakes do not strand a browser.
