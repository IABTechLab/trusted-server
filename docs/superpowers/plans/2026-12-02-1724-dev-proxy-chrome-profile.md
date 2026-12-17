# Kept Chrome profile and DevTools port implementation plan

> Implementation record. The design is
> [`2026-12-02-1724-dev-proxy-chrome-profile-design.md`](../specs/2026-12-02-1724-dev-proxy-chrome-profile-design.md).

**Goal:** Add `--chrome-user-data-dir` and `--chrome-debug-port` to
`ts dev proxy --launch chrome` for
[#1724](https://github.com/IABTechLab/trusted-server/issues/1724). A human clears
a bot challenge once in a kept profile, and automation attaches through a
loopback DevTools endpoint.

**Architecture:** `config::resolve` validates the flags and produces
`ChromeLaunchOptions`. Before CA loading and bind, Chrome preflight rejects
managed overrides, checks and prepares the directory, and checks the port.
Strict launch requires a fresh lock naming the spawned PID and either a
DevTools announcement or a startup request to the proxy. A kept launch prints the mapped
URL instead of passing it to Chrome. With either option, launch failures are
fatal. Behavior without the options is unchanged.

**Tech stack:** Rust, clap, error-stack, `rustix` (`process` and `system`
features, already in the lockfile), `tempfile`, macOS Core Foundation, and the repository Node version for the runtime
proof, using its global `fetch` and `WebSocket`.

**Branch:** `feat/1724-dev-proxy-chrome-profile`, based on `origin/main` at
`ab5c24f73`. One PR. Commit boundaries are marked below.

## Task 1: Flags and resolved configuration

Files: `crates/trusted-server-cli/src/commands/dev/proxy/mod.rs` and
`crates/trusted-server-cli/src/commands/dev/proxy/config.rs`.

- [x] Add `chrome_user_data_dir: Option<String>` and
      `chrome_debug_port: Option<u16>` to `ProxyArgs`, with the help text from
      the spec's CLI surface section.
- [x] Add `ChromeLaunchOptions { user_data_dir: Option<PathBuf>, debug_port: Option<ChromeDebugPort> }`
      with `is_strict()`, and a `chrome` field on `ResolvedConfig`. Update every
      `ResolvedConfig` literal in tests and `tests/` support code. Find them with
      `rg -n 'ResolvedConfig \{' crates/trusted-server-cli`.
- [x] Write the failing tests first, in `config.rs` tests:
  - [x] Each flag with no `--launch`, and with `--launch firefox`, returns
        `ChromeOptionWithoutChrome` naming that flag. With both flags set, the
        error names `--chrome-user-data-dir`.
  - [x] `--launch all` and `--launch firefox,chrome` accept both flags.
  - [x] A relative `--chrome-user-data-dir` resolves to an absolute path under
        the current directory.
  - [x] `--chrome-debug-port 18080` with the default `--listen` returns
        `ChromeDebugPortConflict`. Port `0` with `--listen 127.0.0.1:0` is
        accepted.
  - [x] Default-directory rejection through an injectable helper. Linux cases:
        `CHROME_CONFIG_HOME`, `XDG_CONFIG_HOME`, the `~/.config` fallback, a
        relative override resolved against the working directory, a symlink to a default
        directory, and a default directory that does not exist yet. macOS entries
        run under `cfg(target_os = "macos")`.
  - [x] Without either flag, `ResolvedConfig.chrome` is all `None` and
        `is_strict()` is false.
- [x] Run the tests and confirm they fail for the expected reasons.
- [x] Implement:
  - [x] Add the `ConfigError` variants with the exact messages from the spec.
  - [x] `fn default_chrome_user_data_dirs(env: impl Fn(&str) -> Option<OsString>, home: &Path) -> Vec<PathBuf>`
        under `cfg(target_os = …)`. The `resolve` path supplies `std::env::var_os`
        and `directories::BaseDirs`.
  - [x] `fn normalize_for_compare(path: &Path) -> PathBuf`: canonicalize the path
        if it exists, else canonicalize the parent and join the file name, else
        return the absolute path.
  - [x] Wire the checks into `resolve` after `launch` is parsed and `listen` is
        known.
- [x] Rerun the tests until they pass.

Run:

```bash
cargo test_cli_linux commands::dev::proxy::config
```

**Commit 1:** `Add Chrome user data dir and debug port options to dev proxy config`.

## Task 2: Arguments and pure helpers

Files: `crates/trusted-server-cli/src/commands/dev/proxy/browser.rs`.

- [x] Write the failing tests first:
  - [x] `configure_chrome` passes the debug port after the proxy argument. It
        preserves native profile path bytes. The legacy argument test keeps
        its first-navigation URL; an explicit kept launch omits it.
  - [x] `parse_singleton_lock("my-host-name-4242")` returns
        `("my-host-name", 4242)`. It returns `None` for `"host"`, `"host-"`,
        `"host-0"`, `"host-abc"`, and `""`.
  - [x] Classify the parsed lock as free, live on this host, stale, or held on
        another host. Share lock reading and decoding between preflight and
        readiness; malformed targets fail preflight and cannot satisfy readiness.
  - [x] Parse Chrome's `DevTools listening on` line for fixed and automatic
        ports. Reject unsupported hosts, ports, and paths.
  - [x] Drive `wait_for_ready` with injected readiness, exit, cancellation,
        clock and sleep. Cover success, early exit, cancellation, and timeout.
- [x] Implement `configure_chrome(cmd, profile, proxy, debug_port, first_host)`
      and the pure helpers. No I/O inside the pure functions.

Run:

```bash
cargo test_cli_linux commands::dev::proxy::browser
```

## Task 3: Preflight

Files: `browser.rs`, `crates/trusted-server-cli/Cargo.toml`, root `Cargo.toml`,
and `Cargo.lock`.

- [x] Add `rustix = "1.1"` to root `[workspace.dependencies]`. In the CLI's
      `cfg(any(target_os = "macos", target_os = "linux"))` block, add
      `rustix = { workspace = true, features = ["process", "system"] }`. Check
      that `cargo tree -p trusted-server-cli --target x86_64-unknown-linux-gnu -i rustix`
      shows the existing 1.1.4 and that the lockfile adds no new packages.
- [x] Write the failing tests first, using temporary directories:
  - [x] A missing directory is created recursively with mode `0700`. An existing
        directory keeps its mode. A regular file at the path fails with the
        "not a directory" message.
  - [x] A `SingletonLock` symlink to a simulated live Chrome fails with
        "already using … (pid N)".
  - [x] A symlink to `<this host>-<reaped child pid>` passes. Spawn `true`, wait
        for it, then use its pid.
  - [x] A symlink to `other-host-1` fails with the other-host message. A regular
        file named `SingletonLock` fails with the unreadable-lock message.
  - [x] Do not read or delete Chrome's endpoint file. Read the spawned child's
        announcement only when a debugging port is requested.
  - [x] A port held by a test `TcpListener` fails with the not-available message.
        Port `0` skips the check.
  - [x] With `is_strict()` false, preflight does nothing.
- [x] Implement `pub fn chrome_preflight(opts: &ChromeLaunchOptions) -> Result<ChromeLaunchOptions, Report<ProxyError>>`.
      The hostname comes from `rustix::system::uname().nodename()`. Liveness
      comes from `rustix::process::test_kill_process`: `Ok` and `EPERM` mean alive,
      `ESRCH` means dead, and anything else counts as alive. Check the executable
      of a live process for PID reuse before declaring the profile busy.
- [x] In `proxy::run`, call `browser::chrome_preflight(&cfg.chrome)` right after
      `config::resolve` and before `restore_system_proxy_if_pending(…, false)`.
      Store the checked options. Strict mode refuses a forced `UserDataDir`
      policy on macOS, then rechecks policy and the kept lock before spawn.

Run:

```bash
cargo test_cli_linux commands::dev::proxy
```

## Task 4: Strict launch, endpoint wait, and output

Files: `browser.rs`, `mod.rs`, and `server.rs`.

- [x] Restructure `launch_chrome(state, cancel) -> Result<(), Report<ProxyError>>`:
  - [x] Profile: use the kept directory when set, otherwise `make_temp_dir`.
        With a kept directory, no `TempDir` exists and nothing deletes it.
  - [x] Strict mode returns errors with the spec's messages for a temp dir
        failure, a missing launcher, and a spawn failure. Non-strict mode keeps
        today's `output::warn` text and returns `Ok(())`. Factor the shared
        failure points so each one has a strict message and a non-strict
        warning, and do not reword the existing warnings.
  - [x] Wait for a fresh profile lock naming the child, plus the matching
        DevTools announcement or a unique local startup request. Keep log forwarding separate
        from readiness. On success, print the kept directory, suggested URL
        and validated endpoint as applicable. On failure or cancellation,
        kill and reap Chrome, then drop any temporary profile.
  - [x] Then hand `child` and the optional `TempDir` to the existing reaper
        thread.
- [x] `browser::launch` propagates `launch_chrome` errors. Firefox and Safari
      launch commands are unchanged. During cancellation do not dispatch later browsers.
- [x] In `proxy::run`, when the `browser::launch` task returns an error, call
      `browser::restore_system_proxy_if_pending(&cfg.ca_dir, true)` before
      returning it.
- [x] Cover the fatal path in `run`. Done: `run` reuses
      `finish_interrupted_run`, whose order is already unit-tested. The Safari
      restore is a no-op on Linux, so the new CLI tests check the observable
      result instead: a non-zero exit with the launcher message, and preflight
      failing before the CA exists. Note this choice in the PR.
- [x] Manual smoke on this machine with a throwaway directory:
  - [x] `--launch chrome --chrome-debug-port 0` prints the endpoint, and
        `curl http://127.0.0.1:<PORT>/json/version` answers.
  - [x] A second proxy on the same `--chrome-user-data-dir` fails with the in-use
        message.
  - [x] `--chrome-user-data-dir ~/.config/google-chrome` is rejected.

Run:

```bash
cargo test_cli_linux commands::dev::proxy
cargo build_cli_linux
```

**Commit 2:** `Launch Chrome with a kept profile and DevTools endpoint from dev proxy`
(covers tasks 2 to 4).

## Task 5: CLI help test

Files: `crates/trusted-server-cli/tests/proxy_cli.rs`.

- [x] Extend `linux_dev_proxy_help_is_available`, or add a sibling test, so the
      help output contains `--chrome-user-data-dir` and `--chrome-debug-port`.

Run:

```bash
cargo test_cli_linux --test proxy_cli
```

Fold this into commit 2.

## Task 6: Runtime proof script

Files: `scripts/test-linux-dev-proxy-launch.mjs`, new.

- [x] Write a standalone Node ES module that uses only the standard library.
      Start it with a header comment describing purpose, requirements, and usage,
      in the style of `scripts/check-ci-node-pin.mjs`.
- [x] Arguments: `--browser <google-chrome-stable|chromium|…>` (required),
      `--ts <path>` (default `target/x86_64-unknown-linux-gnu/debug/ts`), and
      `--logs <dir>` (default a new directory under `os.tmpdir()`).
- [x] Fail fast when `DISPLAY` and `WAYLAND_DISPLAY` are both unset, or when
      `certutil`, the browser, or `ts` is missing.
- [x] Implement the steps from the spec's runtime proof section. Notes:
  - [x] Override `HOME` and XDG paths. Link only the Wayland socket into the
        disposable runtime directory and explicitly disable session-bus
        autolaunch. Prepend the browser shim directory to `PATH`.
  - [x] Read proxy stdout and stderr line by line from the child pipes for the
        `ts dev proxy listening on` and `Chrome DevTools listening on` lines.
        Apply a deadline and save full logs under `--logs`.
  - [x] A minimal CDP client: send JSON with incrementing `id`s over the global
        `WebSocket` and resolve on the matching response.
  - [x] Open the fixture after CDP attaches. For the in-use case, wait for the
        process and its output to close within 15 s before checking the error.
  - [x] Send SIGKILL only to a direct child, never to a PID taken from a lock.
  - [x] In `finally`, stop proxies, close attached browsers over CDP, and close
        the fixture server.
- [x] Run it against Chrome and Chromium on this machine. Keep the logs for the
      PR.

Run:

```bash
cargo build_cli_linux
node scripts/test-linux-dev-proxy-launch.mjs --browser chromium
node scripts/test-linux-dev-proxy-launch.mjs --browser google-chrome-stable
```

**Commit 3:** `Add Node runtime proof for dev proxy Chrome launch options`.

## Task 7: Documentation and changelog

Files: `docs/guide/ts-dev-proxy.md` and `CHANGELOG.md`.

- [x] Add the "Keep a Chrome profile and attach automation" subsection after
      "Explicit rule and browser launch". It covers:
  - [x] the workflow: solve the challenge once, relaunch, attach
  - [x] the example command with `example.com` and `example.net` hosts
  - [x] startup output and the manual first navigation for a kept directory
  - [x] a Playwright `chromium.connectOverCDP('http://127.0.0.1:9222')` snippet
  - [x] chrome-devtools-mcp `--browserUrl=http://127.0.0.1:9222`
  - [x] `0` for an automatic port
  - [x] the security warning, loopback-only binding, and treating the kept
        directory like a credential store
  - [x] default-directory rejection, existing CA trust covering the profile, and
        Chrome outliving the proxy
- [x] Update the Chrome row in "Browser details".
- [x] Add troubleshooting rows for "Chrome is already using …" and
      "--chrome-debug-port … is not available".
- [x] Add the Node script to "Isolated Linux browser proof".
- [x] Add a `CHANGELOG.md` Unreleased, Added entry.
- [x] Format the changed Markdown with the repository's Prettier. The Linux plan
      used the JS workspace binary:
      `cd docs && PATH="$PWD/../crates/trusted-server-js/lib/node_modules/.bin:$PATH" npm run format`.
      Format only the changed files if the run touches others.

**Commit 4:** `Document dev proxy Chrome profile and DevTools options`.

## Task 8: Verification and handoff

- [ ] Run:

```bash
cargo fmt --all -- --check
cargo clippy-cli
cargo clippy --package trusted-server-cli --target x86_64-unknown-linux-gnu --all-targets -- -D warnings
./scripts/test-cli.sh
cargo run --manifest-path crates/trusted-server-cli/Cargo.toml \
  --target x86_64-unknown-linux-gnu --bin ts -- dev lint domains --changed-vs origin/main
git diff --check origin/main
```

- [ ] Do the manual proof from the spec against a real bot-protected publisher
      through a TS deployment:
  - [ ] solve once, relaunch, and confirm no new challenge
  - [ ] attach with Playwright `connectOverCDP`
  - [ ] attach with chrome-devtools-mcp
  - [ ] record the browser versions
  - [ ] keep publisher names out of the repository and PR text
- [ ] Get an independent review of the combined diff, covering correctness and
      style, and resolve the findings.
- [ ] Draft two follow-up issues and show them to the user before filing:
  1. The temporary Chrome and Firefox profiles leak when the proxy exits before
     the browser.
  2. Port `scripts/test-linux-dev-proxy-browser.py` to Node.
- [ ] Open the PR with the user's approval. The description includes:
  - [ ] `Closes #1724`
  - [ ] the two deviations from the issue: the flag name and fatal failures
  - [ ] test evidence and proof-script output
  - [ ] the manual attach evidence
  - [ ] macOS runtime unverified, with CI covering compilation and unit tests
  - [ ] links to the follow-up issues

## Implementation notes

Changes from the first draft are recorded in the review rounds below.
`DevCommand::Proxy` boxes `ProxyArgs` to keep the enum variants balanced.

Initial task 6 results on this machine:

- `node scripts/test-linux-dev-proxy-launch.mjs --browser chromium` passed on
  Chromium 155.0.8059.84.
- `--browser google-chrome-stable` passed on Google Chrome 158.0.8127.36.
- Pointed at an older `ts` without the options, the script fails with
  `unexpected argument '--chrome-user-data-dir'`.

## Review fixes

### Round 1 (historical)

An independent review of `ab5c24f73..5e6c60619` found these. Each was checked
against the code before fixing.

- [x] R1: a fixed `--chrome-debug-port` never finished startup, because Chrome
      writes `DevToolsActivePort` only for port `0`. Readiness now comes from the
      spawned Chrome's `DevTools listening on` stderr line, copied through to
      the proxy's stderr at that stage. Round 2 withholds raw endpoints. The
      stale-file deletion is gone.
- [x] R2: `$HOME/not-yet/../.config/google-chrome` passed the default check, and
      preflight then worked inside the real profile. Preflight now canonicalizes
      after creating the directory, checks again, and launches with that path.
- [x] R3: with only `--chrome-user-data-dir`, a Chrome that exited at startup
      went unnoticed. The launch now waits for `SingletonLock` to name the
      spawned pid.
- [x] R4: two launches on one directory could report the other Chrome's
      endpoint. Readiness from the spawned process covers this.
- [x] R5: Ctrl-C during the readiness wait skipped cleanup. `proxy::run` now
      watches for Ctrl-C during launch and cancels the wait through a shared
      flag.
- [x] R6: the proof fixture reissued its cookie on relaunch. It now issues it
      only during the first launch, and the first request after relaunch must
      send it. The proof also covers a fixed port and Chrome outliving the
      proxy.
- [x] R7: the missing-launcher messages are built from `CHROME_LAUNCHERS`.
- [x] R8: no function-local imports.
- [x] R9: test messages follow the repository's `should ...` and descriptive
      assertion conventions.

After the fixes, the updated proof script passed on Chromium 155.0.8059.84 and
Google Chrome 158.0.8127.36, including the fixed-port relaunch and Chrome
outliving the proxy.

### Round 2

- [x] Scope the three Linux-only CLI helpers to Linux (R1).
- [x] Refuse managed macOS profile overrides, require expected lock ownership
      before reporting an endpoint, and expand the default-directory lists
      (R2, R3).
- [x] Recheck the kept lock before starting Chrome and omit the first URL so a
      losing launch cannot forward it. Keep one SIGINT listener and stop
      dispatching browsers on cancellation (R4, R5, R7).
- [x] Drain Chrome's stderr separately from the log sink, preserve native path
      bytes, and reject a duplicate strict Chrome launch (R6, R8, R9).
- [x] Disable D-Bus autolaunch in the proof, reject Chrome flags on CA
      subcommands, and check the refusal after output has drained (R10–R12).
- [x] Bring the plan in line with the design, resolve the automatic port once,
      and share lock decoding (R13–R15).

The updated proof passed on headless Chromium 155.0.8059.84 on Linux. macOS
managed policy, headed browser, and live Playwright and MCP attach were not
rerun for this round.

### Startup and PID reuse follow-up

- [x] Reproduce an exit after lock acquisition. Require a per-launch startup
      GET returning 204 when no debug port is requested. No mapped site or
      debugging interface is needed for this check.
- [x] Distinguish an unrelated executable using an old PID from a live Chrome.
      Require replacement of any pre-existing lock even when its target names
      the newly assigned child PID.
- [x] Verify profile-only startup and Playwright `connectOverCDP` separately
      with isolated headless Chromium on Linux. Managed macOS runtime and live
      publisher validation remain unverified.

## Acceptance mapping

| Issue criterion                                          | Covered by                                                                   |
| -------------------------------------------------------- | ---------------------------------------------------------------------------- |
| Options in `--help` and the guide, with the port warning | Task 5 and task 7                                                            |
| Unchanged arguments and cleanup without the options      | Existing argument test (task 2), non-strict path (task 4)                    |
| Unit tests for each option, both together, and rejection | Task 1 and task 2                                                            |
| Profile survives exit, cookies persist                   | Proof script steps 7 and 8 (task 6)                                          |
| `/json/version` responds, `connectOverCDP` attaches      | Proof script step 5 for raw CDP. Manual Playwright and MCP attach in task 8  |
| Profile in use fails clearly                             | Task 3 unit tests, proof script step 6                                       |
| Linux and macOS                                          | Linux proof (task 6). macOS compile and unit tests in CI, runtime unverified |
