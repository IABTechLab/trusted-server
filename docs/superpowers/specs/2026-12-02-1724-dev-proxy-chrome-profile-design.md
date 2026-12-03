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

This design was agreed on 2026-12-02. It differs from the issue in two places:

- The path flag is `--chrome-user-data-dir`, not `--chrome-profile`. In Chrome,
  a profile is a subdirectory such as `Default` inside the user data directory,
  selected with `--profile-directory`. Playwright and the DevTools MCP both call
  the whole directory `userDataDir`.
- Every Chrome launch failure is fatal when either new option is set, not only
  a profile that is already in use.

The design builds on §9 of the
[`ts dev proxy` design](2026-06-22-ts-dev-proxy-design.md). Firefox, Safari,
certificate handling, and launches without the new options are unchanged.

## Decisions

| Topic                | Decision                                                                                                                                                                                                                                                         |
| -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Profile flag         | `--chrome-user-data-dir <DIR>`, a path. Relative paths resolve against the working directory. A missing directory is created with mode `0700`. The proxy never deletes it.                                                                                       |
| Port flag            | `--chrome-debug-port <PORT>`, value required. `0` lets Chrome choose a free port. No default port.                                                                                                                                                               |
| Independence         | Each option works alone. A debug port with the temporary profile is allowed.                                                                                                                                                                                     |
| Scope check          | Either option without `chrome` in `--launch` is a configuration error. `--launch all` includes Chrome.                                                                                                                                                           |
| Failure policy       | With either option set, any Chrome launch failure stops the proxy with a non-zero exit. Without them, failures stay warnings exactly as today.                                                                                                                   |
| Profile in use       | Read the `SingletonLock` symlink before spawning. It is in use if the recorded host differs from this host, or if the host matches and the recorded process is alive.                                                                                            |
| Default directories  | Always reject a path that resolves to a default Chrome or Chromium user data directory, with or without a debug port.                                                                                                                                            |
| Readiness            | Wait up to 60 seconds for the spawned Chrome. With a debug port, read its `DevTools listening on` stderr line. With only a kept directory, wait for `SingletonLock` to name its pid. Revised after review: Chrome writes `DevToolsActivePort` only for port `0`. |
| Default re-check     | After creating the directory, check its real path against the default directories again and launch with that path. Added after review.                                                                                                                           |
| Port preflight       | For a non-zero port, briefly bind `127.0.0.1:<PORT>` before launch and fail at once if it is taken.                                                                                                                                                              |
| Preflight ordering   | Run every Chrome preflight check after argument resolution and before startup Safari recovery, CA loading, and the proxy bind.                                                                                                                                   |
| Failure after spawn  | Kill the Chrome process the proxy started before returning the error.                                                                                                                                                                                            |
| Browser lifetime     | Unchanged. Chrome outlives the proxy. The guide says so.                                                                                                                                                                                                         |
| Ctrl-C during launch | Cancel the readiness wait, kill the Chrome still being waited on, run the usual interrupt cleanup, and exit with status 0. Added after review.                                                                                                                   |
| Output               | Human-readable lines through `output::info`. No JSON mode.                                                                                                                                                                                                       |
| Runtime proof        | A new standalone Node script, `scripts/test-linux-dev-proxy-launch.mjs`. The existing Python proof stays unchanged.                                                                                                                                              |
| macOS                | The same code builds on macOS. CI compiles and unit-tests it on `macos-latest`. No macOS runtime proof is required before merge.                                                                                                                                 |

## CLI surface

Add to `ProxyArgs` in `crates/trusted-server-cli/src/commands/dev/proxy/mod.rs`:

```rust
/// Use DIR as Chrome's user data directory and keep it after Chrome exits.
/// Requires `--launch` with chrome. Must not be a default Chrome directory.
#[arg(long, value_name = "DIR")]
pub chrome_user_data_dir: Option<String>,

/// Expose Chrome DevTools on 127.0.0.1:PORT (0 picks a free port). Requires
/// `--launch` with chrome. Any local process can then control the browser;
/// use only with dedicated test profiles.
#[arg(long, value_name = "PORT")]
pub chrome_debug_port: Option<u16>,
```

`String` matches the existing path options. Clap's `u16` parsing rejects values
above 65535. The two fields push `ProxyArgs` past Clippy's
`large_enum_variant` threshold, so `DevCommand::Proxy` boxes it, as
`Command::Audit` already does.

Example:

```bash
ts dev proxy \
  --map www.example-publisher.com=ts-staging.example.net \
  --rewrite-host \
  --launch chrome \
  --chrome-user-data-dir ~/.local/share/ts-dev-proxy/chrome/example-publisher \
  --chrome-debug-port 9222
```

## Resolved configuration

`ResolvedConfig` gains:

```rust
pub struct ChromeLaunchOptions {
    /// Absolute path. `None` keeps today's temporary profile.
    pub user_data_dir: Option<PathBuf>,
    pub debug_port: Option<u16>,
}

impl ChromeLaunchOptions {
    /// True when either option is set. This turns Chrome launch failures fatal.
    pub fn is_strict(&self) -> bool;
}
```

`config::resolve` performs these checks without touching the filesystem except
for read-only canonicalization:

1. If either option is set and the parsed `--launch` list has no
   `Browser::Chrome`, return `ConfigError::ChromeOptionWithoutChrome { flag }`.
   Check `--chrome-user-data-dir` first, so the error is stable when both are set.
2. Make the user data dir absolute with `std::path::absolute`. A value it
   rejects, such as an empty string, returns
   `ConfigError::ChromeUserDataDir { path }`.
3. Compare it against the default directories listed below. Normalize both
   sides the same way: canonicalize the path if it exists, otherwise canonicalize
   its parent and append the final component, otherwise keep the absolute path.
   The parent rule matters because Chrome creates a missing
   `~/.config/google-chrome` and then treats it as the default directory. A match
   returns `ConfigError::ChromeDefaultUserDataDir { path }`.
4. If the debug port is non-zero and equals the parsed `--listen` port, return
   `ConfigError::ChromeDebugPortConflict { port }`. Otherwise Chrome would fail to
   bind and the proxy would wait out the 60-second timeout.

### Default user data directories

The list comes from a function that takes injected environment lookups and a
home directory, so tests never depend on the real environment.

Linux lists the entries below under every one of these roots: `~/.config`, plus
`CHROME_CONFIG_HOME` and `XDG_CONFIG_HOME` when set and absolute. Chrome uses
the first of `CHROME_CONFIG_HOME`, `XDG_CONFIG_HOME` and `~/.config`. Rejecting
under all of them avoids copying that precedence and only rejects more
real-profile paths.

- `<config>/google-chrome`
- `<config>/google-chrome-beta`
- `<config>/google-chrome-unstable`
- `<config>/chromium`

macOS, under `~/Library/Application Support`:

- `Google/Chrome`
- `Google/Chrome Beta`
- `Google/Chrome Canary`
- `Chromium`

All entries are rejected regardless of which launcher discovery picks.

### New configuration errors

| Variant                              | Message                                                                                                                                  |
| ------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `ChromeOptionWithoutChrome { flag }` | `{flag} requires --launch to include chrome`                                                                                             |
| `ChromeUserDataDir { path }`         | `` invalid --chrome-user-data-dir `{path}` ``                                                                                            |
| `ChromeDefaultUserDataDir { path }`  | `--chrome-user-data-dir {path} is a default Chrome or Chromium user data directory; use a dedicated directory for proxied test sessions` |
| `ChromeDebugPortConflict { port }`   | `--chrome-debug-port {port} is the proxy --listen port; pick another port or pass 0`                                                     |

## Launch flow

```mermaid
flowchart TD
    Resolve[config::resolve validates flags] --> Strict{Chrome options set?}
    Strict -->|No| Today[Unchanged startup and warn-only Chrome launch]
    Strict -->|Yes| Preflight[Chrome preflight]
    Preflight --> Dir[Create or check user data dir]
    Dir --> Real{Real path a default dir?}
    Real -->|Yes| Fail[Exit non-zero with message]
    Real -->|No| Lock{SingletonLock held?}
    Lock -->|Live or other host| Fail
    Lock -->|Absent or stale| Port{Non-zero port free?}
    Port -->|No| Fail
    Port -->|Yes| Startup[Safari recovery, CA, bind, serve]
    Startup --> Spawn[Spawn Chrome with extra flags]
    Spawn --> Wait{Debug port requested?}
    Wait -->|Yes| Stderr[Wait for the spawned Chrome's DevTools line on stderr]
    Wait -->|No| OwnLock[Wait for SingletonLock to name the spawned Chrome]
    Stderr -->|Announced| Print[Print kept dir and DevTools endpoint]
    OwnLock -->|Owned| Print
    Stderr -->|Exited, 60 s elapsed, or Ctrl-C| Kill[Kill Chrome, restore Safari state, exit]
    OwnLock -->|Exited, 60 s elapsed, or Ctrl-C| Kill
    Print --> Reap[Reap child in background]
```

### Preflight

`browser::chrome_preflight(&ChromeLaunchOptions)` runs from `proxy::run`
directly after `config::resolve` and before the startup
`restore_system_proxy_if_pending` call. It does nothing unless `is_strict()` is
true. It returns the options to launch with, or `Report<ProxyError>` with a
`ProxyError::Browser` context and one attached message. `proxy::run` stores the
returned options in `ResolvedConfig`.

**User data directory.** If the path exists and is not a directory, fail. If it
is missing, create it recursively with mode `0700`. Leave the permissions of an
existing directory alone.

**Real path.** Creating missing components can resolve `..` into a directory the
argument check could not see. For example, `$HOME/not-yet/../.config/google-chrome`
passes `config::resolve` while `not-yet` is missing, and names the default
profile once it exists. So canonicalize the directory right after creating it,
check the real path against the default directories again, and use the real
path for the lock check and the launch. The rejection reuses the
`ConfigError::ChromeDefaultUserDataDir` message. A missing component created
before the rejection stays behind.

**Profile lock.** Call `read_link(<dir>/SingletonLock)`:

- `NotFound` means not locked.
- A target of the form `<host>-<pid>` is split at the last `-`. The pid must
  be a positive integer.
  - If the host differs from this machine's hostname, the profile is in use on
    another machine.
  - If the host matches and the process is alive, the profile is in use here.
  - If the host matches and the process is dead, the lock is stale. Leave it;
    Chrome removes stale locks itself.
- Any other result is treated as in use. That covers an unparseable target, a
  regular file in place of the symlink, and any other I/O error. The message
  names the lock path so the user can delete it by hand.

The hostname comes from `rustix::system::uname().nodename()`. Liveness comes from
`rustix::process::test_kill_process`. `Ok` and `EPERM` mean alive, and `ESRCH`
means dead. Any other error counts as alive. `rustix` 1.1 is already in the
dependency tree through `tempfile` and `gix`. Adding it as a direct dependency
with the `process` and `system` features keeps the CLI free of `unsafe`.
Parsing and the in-use decision are pure functions with an injected hostname
and liveness check.

Chrome writes the same `SingletonLock` format on Linux and macOS.

**Debug port.** For a non-zero port, bind `std::net::TcpListener` on
`127.0.0.1:<PORT>` and drop it. `AddrInUse` and any other bind error are fatal.
Port `0` skips this check. A small race remains between this check and
Chrome's own bind, which is acceptable.

### Spawn

`configure_chrome` gains a `debug_port: Option<u16>` parameter and receives the
effective profile path, either the temporary directory or the kept one. Its
arguments are:

```text
--no-first-run
--no-default-browser-check
--user-data-dir=<profile>
--proxy-server=https=<proxy addr>
--remote-debugging-port=<PORT>      (only when set)
https://<first FROM host>
```

Never add `--remote-debugging-address`. Chrome binds DevTools to loopback by
default. No stealth or automation flags are added.

A kept user data directory is passed through as is. No `TempDir` is created,
and nothing deletes the directory.

With a debug port, Chrome's stderr is piped. A thread copies every line to the
proxy's stderr unchanged and keeps draining until Chrome closes the pipe, so
Chrome never blocks on it. Otherwise stderr is inherited, as today.

### Readiness

A strict launch waits until the Chrome it spawned is ready, polling every
100 ms for up to 60 seconds. The timeout matches `BROWSER_LAUNCH_TIMEOUT` in
`commands/audit/browser.rs`. Readiness is attributed to the spawned process
only:

- **With a debug port**, the spawned Chrome's own stderr line
  `DevTools listening on ws://127.0.0.1:<PORT>/devtools/browser/<id>`. Chrome
  prints it for fixed and automatic ports. It writes `DevToolsActivePort` only
  for port `0`, which is why the first draft of this design, which read that
  file, never finished with a fixed port. For a fixed port, the announced port
  must match. `chromiumoxide` reads the same line for `ts audit`.
- **With only a kept directory**, `SingletonLock` naming this host and the
  spawned process's pid. The native launchers keep that pid: Chromium's is the
  binary itself, and Google Chrome's wrapper script `exec`s the browser.

Each poll checks, in order:

1. Whether the proxy is shutting down on Ctrl-C. `proxy::run` sets a shared
   cancel flag.
2. `child.try_wait()`. A Chrome that exits first fails with its exit status.
   This includes a Chrome that passed its URL to another Chrome already using
   the profile. That Chrome exits without announcing an endpoint or taking the
   lock, so two concurrent launches on one directory cannot both report the
   winner's endpoint.
3. The readiness signal above.

On success, the proxy prints the kept directory and the endpoint, and hands
the `Child` to the existing background reaper thread. With a temporary profile,
that thread still owns the `TempDir`.

The wait is a pure function over injected probe, child-status, cancel, clock and
sleep closures, so tests run without Chrome or real time.

Without either option, nothing waits, as today.

### Output

After Chrome is ready, with `--chrome-user-data-dir`:

```text
Chrome user data dir: <absolute path> (kept)
```

and with `--chrome-debug-port`:

```text
Chrome DevTools listening on http://127.0.0.1:<PORT> (ws://127.0.0.1:<PORT>/devtools/browser/<id>)
```

The http URL is what Playwright `connectOverCDP` and chrome-devtools-mcp
`--browserUrl` take. The ws URL is for clients that need `--wsEndpoint`. The
line follows the existing `ts dev proxy listening on <addr>` pattern so scripts
can parse it.

### Failure handling

When `is_strict()` is true, `launch_chrome` returns
`Result<(), Report<ProxyError>>` and `browser::launch` propagates it. Every one
of these failures is fatal:

| Failure                               | Message (attached to `ProxyError::Browser`)                                                                                                    |
| ------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| User data dir path is not a directory | `--chrome-user-data-dir {path} exists and is not a directory`                                                                                  |
| User data dir cannot be created       | `could not create --chrome-user-data-dir {path}: {err}`                                                                                        |
| User data dir cannot be resolved      | `could not resolve --chrome-user-data-dir {path}: {err}`                                                                                       |
| Real path is a default directory      | `--chrome-user-data-dir {path} is a default Chrome or Chromium user data directory; use a dedicated directory for proxied test sessions`       |
| Locked by a live process on this host | `Chrome is already using {path} (pid {pid}); close that Chrome window or choose another --chrome-user-data-dir`                                |
| Locked by another host                | `{path} is locked by Chrome on host {host}; close it there or choose another --chrome-user-data-dir`                                           |
| Lock unreadable or unparseable        | `cannot read Chrome profile lock {lock path} ({detail}); if no Chrome is using this directory, delete the lock file and retry`                 |
| Debug port in use                     | `--chrome-debug-port {port} is not available on 127.0.0.1 ({err}); choose another port or pass 0`                                              |
| Temporary profile cannot be created   | `could not create a temporary Chrome profile: {err}`                                                                                           |
| No native launcher                    | `no native Chrome launcher found; tried {launchers}`, listing `CHROME_LAUNCHERS`                                                               |
| Spawn failed                          | `could not launch Chrome: {err}`                                                                                                               |
| Chrome exited before it was ready     | `Chrome exited ({status}) before reporting a DevTools endpoint` or `before taking its user data directory`, then `; see Chrome's output above` |
| Readiness timeout                     | `Chrome did not finish reporting a DevTools endpoint within 60 s`, or `taking its user data directory`                                         |

On macOS the no-launcher case is a spawn failure, because the launcher path is
fixed.

After a spawn, the readiness failures kill the child, wait for it, and drop the
temporary profile if one exists. A killed Chrome leaves a stale
`SingletonLock` behind, which the next preflight handles.

`browser::launch` runs browsers in `--launch` order. When it returns an error,
`proxy::run` calls `browser::restore_system_proxy_if_pending(&cfg.ca_dir, true)`
through the existing `finish_interrupted_run` before returning, so a Safari
launch that ran before Chrome cannot leave the system proxy changed.

### Ctrl-C during launch

A strict launch can wait up to a minute, so `proxy::run` also watches for Ctrl-C
while the launch task runs. On Ctrl-C it sets the cancel flag and waits for the
launch task to return. The Chrome readiness wait sees the flag within one poll
and kills the Chrome it was waiting on; a browser launch already in progress,
such as Safari's `networksetup`, finishes first. Then the proxy runs the usual
interrupt cleanup, including the Safari restore, and exits with status 0, as
Ctrl-C does after startup. A Chrome that was already ready still outlives the
proxy.

Without the options, `launch_chrome` keeps today's warn-and-continue behavior
and messages.

## Unchanged behavior

- Chrome arguments and temporary-profile cleanup when neither option is set.
  The existing `chrome_arguments_preserve_https_only_proxy_and_first_navigation`
  expectations stay the same. Only the call site gains a `None` argument.
- Launcher discovery, including skipping Snap and Flatpak.
- Dev CA trust. On Linux, the user NSS database already covers every native
  Chrome profile, kept or temporary. On macOS, the login keychain does the same.
- The proxy does not stop a ready Chrome on shutdown. With a kept profile,
  Chrome stays open after Ctrl-C, and proxied requests fail with
  `ERR_PROXY_CONNECTION_FAILED` until the window is closed. With a debug port,
  Chrome's stderr goes through the proxy; after the proxy exits, Chrome's writes
  to it fail and Chrome keeps running. The proof script checks this.

## Security

- Any local process can drive the browser through the DevTools port. It can read
  cookies and page content, and it can navigate. Use the port only with
  dedicated test profiles. Do not add `--remote-allow-origins`, because Chrome's
  default refusal of WebSocket connections that carry an `Origin` header is what
  keeps web pages off the port.
- The port binds only to loopback. The proxy never adds
  `--remote-debugging-address`, even with `--allow-non-loopback`.
- Rejecting the default directories keeps the user's real cookies out of a
  MITM-proxied session that may also be debuggable.
- Chrome 136 and later ignore `--remote-debugging-port` on the default user data
  directory. That rejection would apply anyway.
- A kept directory contains clearance and session cookies for the mapped sites.
  The guide says to treat it like a credential store.

## Testing

### Unit tests (`config.rs` and `browser.rs`)

- Arguments with a debug port only, a kept directory only, and both. The
  existing argument test passes unchanged.
- Each option without `chrome` in `--launch` is rejected, including with
  `--launch firefox`. `--launch all` and `--launch firefox,chrome` are accepted.
- A relative user data dir resolves to an absolute path.
- The Linux default list covers `~/.config` and absolute `CHROME_CONFIG_HOME`
  and `XDG_CONFIG_HOME` roots, and ignores relative ones. Rejection also covers
  a symlink to a default directory, a missing default reached through a
  symlinked parent, and a default directory that does not exist yet. `resolve`
  rejects the platform's first default directory. macOS entries run under
  `cfg(target_os = "macos")`.
- An empty user data dir is rejected.
- Port conflict with `--listen` is rejected. Port `0` with `--listen …:0` is
  accepted.
- Lock target parsing covers a host containing `-`, a missing pid, pid `0`, and
  non-numeric input.
- The in-use decision covers an absent lock, a live pid on this host, a dead pid
  on this host, another host, and an unparseable target.
- Preflight on temporary directories with a real symlink: the current pid counts
  as live, and a reaped child's pid counts as dead. Also: directory creation with
  mode `0700` and a canonical result, a non-directory path, a taken port held by
  the test, and a `not-yet/../<default>` path that is rejected after creation
  while a sentinel file in the default directory survives.
- `DevTools listening on` parsing: a valid line, a line with a log prefix, and
  rejection of other hosts, non-numeric, signed, zero and out-of-range ports, a
  page path, an empty id, and unrelated lines.
- The stderr forwarder copies bytes verbatim, including invalid UTF-8, and
  announces exactly one endpoint.
- The readiness wait: success on the third poll, early child exit before the
  probe, cancellation, and timeout.
- The lock-ownership probe matches only the given host and pid.

### CLI tests (`tests/proxy_cli.rs`)

These run the real binary with an isolated CA directory and `--listen 127.0.0.1:0`.

- `ts dev proxy --help` lists `--chrome-user-data-dir` and `--chrome-debug-port`.
- On Linux with an empty `PATH`, `--launch chrome --chrome-debug-port 0` exits
  non-zero with the missing-launcher message.
- On Linux with an empty `PATH`, plain `--launch chrome` prints today's warning
  and keeps running.
- A `--chrome-user-data-dir` that is a file fails, and the CA directory stays
  empty, which shows the preflight runs before the CA is generated.

On Linux, a fake `google-chrome` shell script first on `PATH` stands in for
Chrome, so these need no browser:

- A fixed `--chrome-debug-port` reports the endpoint the fake announces on
  stderr, and the fake's own line still reaches the proxy's output.
- With only `--chrome-user-data-dir`, a fake that exits with status 3 makes the
  proxy exit non-zero with the early-exit message.
- With only `--chrome-user-data-dir`, a fake that creates `SingletonLock` for
  its own pid makes the proxy print the kept directory and keep running.
- SIGINT while the proxy waits for a fake that never announces an endpoint
  exits with status 0 and kills the fake.

### Runtime proof (`scripts/test-linux-dev-proxy-launch.mjs`)

This is a manual, standalone Node 24 script with no dependencies. It uses the
global `fetch` and `WebSocket` for CDP. It needs a built `ts`, `certutil`, a
native Chrome or Chromium, and `DISPLAY` or `WAYLAND_DISPLAY`. It fails fast
without them. Like the Python proof, it never touches the real HOME, CA, or NSS
databases.

1. Create a disposable HOME with an XDG NSS database and run `ca install` with a
   disposable `--ca-dir`. Use a disposable `XDG_RUNTIME_DIR` with only the
   Wayland socket linked in, and unset `DBUS_SESSION_BUS_ADDRESS`, so Chrome
   cannot reach the caller's session bus or keyring.
2. Start a local HTTP fixture. During the first launch only, it answers a
   request without the cookie with
   `ts_launch_proof=1; Max-Age=86400; Path=/; Secure`. It records each request's
   `Cookie` header.
3. Put a `google-chrome` shim on `PATH` that points at the selected browser.
4. Run `ts dev proxy --listen 127.0.0.1:0` with mapping
   `example.com=origin.example.com:<port>`, plus
   `--resolve origin.example.com:127.0.0.1`, `--upstream-plaintext`,
   `--launch chrome`, `--chrome-user-data-dir <home>/kept`, and
   `--chrome-debug-port 0`.
5. Parse the DevTools line and assert the host is `127.0.0.1`. `GET /json/version`
   and assert the `Browser` field. Connect to the ws URL, wait for a
   `Target.getTargets` page on `https://example.com/`, and confirm
   `Storage.getCookies` returns the proof cookie.
6. Start a second proxy with the same directory. Assert a non-zero exit and the
   in-use message, and assert no second Chrome window opened.
7. Send `Browser.close` over CDP, wait for `SingletonLock` to disappear, and stop
   the proxy with SIGINT.
8. Relaunch on the same directory with a fixed `--chrome-debug-port`. Assert
   the reported endpoint uses that port, `Storage.getCookies` still has the
   cookie, and the first request the fixture receives already sends it.
9. Stop the proxy with SIGINT. Assert Chrome is still running and answers
   `Browser.getVersion` over CDP.
10. Kill that Chrome with SIGKILL, using the pid from `SingletonLock`. Relaunch
    once more and assert it starts. This proves stale-lock handling.
11. Clean up every process and print `PASS` with the browser version.

### Manual proof for the PR

Against a real bot-protected publisher through a TS deployment:

1. Solve the challenge once in a kept profile.
2. Relaunch the proxy and confirm the challenge does not return.
3. Attach with Playwright `chromium.connectOverCDP('http://127.0.0.1:<PORT>')`
   and with chrome-devtools-mcp `--browserUrl`.

Record the browser version and the outcome in the PR. Leave publisher names out
of the repository.

## Documentation

`docs/guide/ts-dev-proxy.md`:

- A new subsection, "Keep a Chrome profile and attach automation", under
  "Explicit rule and browser launch". It covers the bot-challenge workflow, the
  example command, the two printed lines, attach commands for Playwright and
  chrome-devtools-mcp, and the security warning. It also covers loopback-only
  binding, NSS or keychain trust already covering the profile, the rejection of
  default directories, and Chrome outliving the proxy.
- Update the Chrome row in "Browser details" for a temporary or kept user data
  dir and the optional debugging port.
- Add troubleshooting rows for "profile is already in use", "debug port not
  available", and "Chrome exited before it was ready".
- In "Isolated Linux browser proof", add how to run the new Node script.

Add a `CHANGELOG.md` entry under Unreleased, Added.

Examples use `example-publisher.com` and `example.net` hosts.

## Follow-ups (separate issues, not in this change)

1. The temporary Chrome and Firefox profiles leak when the proxy exits before the
   browser, because the reaper thread dies with the process. Filed as
   [#1725](https://github.com/IABTechLab/trusted-server/issues/1725).
2. Port `scripts/test-linux-dev-proxy-browser.py` to Node and remove the
   repository's only Python script.

## Out of scope

- Firefox and Safari launch changes.
- Stealth flags, automation flags, and certificate handling.
- Stopping Chrome when the proxy exits.
- Named profiles resolved under the dev-proxy data directory.
- A `ts audit` option to reuse a kept profile.
- JSON or machine-readable startup output.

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
