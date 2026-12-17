# Dev Proxy

Test a production publisher hostname against a dev or staging upstream — with a
real browser, real TLS, and no DNS change — using `ts dev proxy`.

## What it does

`ts dev proxy` is a TLS-terminating forward (MITM) proxy that runs on your
machine. When you open `https://www.example-publisher.com` in a browser pointed
at it, the address bar shows the production hostname but the request is served
by the upstream you specify — a Trusted Server Compute service, a staging
instance, or `localhost`. No production DNS, Fastly service, or certificate is
touched, and no other users are affected.

**Why a local proxy is necessary.** The browser binds TLS SNI to the URL
hostname. Fastly routes by SNI to the service that owns that domain. So even
if you rewrite `/etc/hosts` or use `--host-resolver-rules`, the SNI still
delivers the request to the production service. The only way to reach a
different upstream while keeping the production hostname in the address bar is
to rewrite the SNI in flight — which requires terminating the browser's TLS
locally.

To terminate TLS, the proxy presents a certificate for the production hostname.
For this to produce a green padlock in Chrome, Firefox, and Safari — and to
satisfy HSTS — the certificate must be signed by a CA the browser trusts. `ts
dev proxy` generates a per-machine Certificate Authority on first run; you trust
it once.

**Primary use case.** Validate routing and behavior of a new or changed Trusted
Server deployment at the publisher's real domain — cookies, `Host`-sensitive
logic, CMP/consent flows, first-party context — before any DNS cutover.

**Non-goals.** Not a production proxy or load-testing tool. Does not modify any
Fastly service. Local only, developer-facing.

## Install and run

`ts dev proxy` supports macOS and Linux. Linux automation supports native
Chrome/Chromium and Firefox. Safari is macOS-only; Windows, Snap and Flatpak
automation are unsupported. Linux commands never use root, change system trust,
or change desktop-wide proxy settings.

Install or update the `ts` binary from the repository root. See
[the CLI guide](./cli.md#install-from-source) for details.

```bash
cargo install-cli
```

Rerun `cargo install-cli` after pulling CLI changes to refresh the installed
binary. Then trust the dev CA once (see
[the development CA](#the-development-ca)), map the production hostname to your
upstream, and launch a browser:

```bash
ts dev proxy ca install
ts dev proxy \
  --map www.example-publisher.com=trusted-server-example.edgecompute.app \
  --rewrite-host \
  --launch chrome
```

`--rewrite-host` sends the upstream `Host: <TO>` so upstreams that reject the
default `Host: <FROM>` — most dev and staging services, which aren't configured
for the production hostname — still serve a page. To keep first-party URLs and
trace authorization on the browser's production origin, configure authenticated
forwarding on the Trusted Server upstream and supply `--forwarder-secret-file`.
See [authenticated forwarding](#authenticated-forwarding).

Run `ts dev proxy --help` to list every flag.

### Passing the rewrite rule

The upstream is always passed explicitly — there is no inference from
`trusted-server.toml` or any config file. Give a single rule with the `-f`/`-t`
shorthand, or one or more `--map FROM=TO` rules:

```bash
ts dev proxy -f www.example-publisher.com -t trusted-server-example.edgecompute.app
```

A bare `ts dev proxy` prints help and exits before proxy startup. An
invocation with explicit options but no complete rewrite rule fails with a
`no rewrite rule` error before touching system proxy state.

Connection options — `--rewrite-host`, `--basic-auth`/`--basic-auth-file`,
`--forwarder-secret-file`, `--insecure`, and `--upstream-plaintext` — apply to every mapping, not per-rule.

### Explicit rule and browser launch

```bash
ts dev proxy \
  --map www.example-publisher.com=trusted-server-example.edgecompute.app \
  --launch chrome,firefox
```

`--launch` takes a comma list (`chrome`, `firefox`, or `safari` on macOS) or `all`.
On Linux, `all` selects Chrome and Firefox; explicit `safari` is rejected. When
omitted the proxy runs without opening any browser. With multiple `--map` rules,
every mapping is proxied. `--launch` normally opens the first rule's `FROM`
hostname. With a kept Chrome profile, open the mapped URL yourself after Chrome
starts.

### Keep a Chrome profile and attach automation

By default, `--launch chrome` uses a fresh temporary profile and no debugging
port. A site may challenge you again because that profile has no cookies from
your last visit. Two Chrome options change that:

- `--chrome-user-data-dir <DIR>` uses `DIR` as Chrome's user data directory. The
  proxy creates a missing directory with mode `0700` and never deletes it, so
  persistent cookies can carry over until they expire or the site rejects them.
- `--chrome-debug-port <PORT>` opens Chrome's remote debugging port on
  `127.0.0.1:<PORT>`. Pass `0` to let Chrome choose a free port.

Each option works alone. Both require exactly one `chrome` in `--launch`, or
`--launch all`. Neither applies to the `ca` subcommands.

```bash
ts dev proxy \
  --map www.example.com=ts-staging.example.net \
  --rewrite-host \
  --launch chrome \
  --chrome-user-data-dir ~/.local/share/ts-dev-proxy/chrome/example-publisher \
  --chrome-debug-port 9222
```

Once Chrome is ready, the proxy prints:

```
Chrome user data dir: /home/you/.local/share/ts-dev-proxy/chrome/example-publisher (kept)
Open https://www.example.com in the launched Chrome window
Chrome DevTools listening on http://127.0.0.1:9222 (ws://127.0.0.1:9222/devtools/browser/<id>)
```

Open the printed URL in that window and solve the challenge. Later launches
with the same directory reuse its cookies. To inspect the browser or open the
URL from automation, attach to the printed endpoint:

```js
// Playwright
const browser = await chromium.connectOverCDP('http://127.0.0.1:9222')
```

```bash
# Chrome DevTools MCP
npx chrome-devtools-mcp@latest --browserUrl http://127.0.0.1:9222
```

With either option set, a Chrome launch failure stops the proxy with an error
instead of a warning. If another Chrome already uses the directory, quit that
Chrome instance or choose another directory. Chrome can still hand startup off
if two launches race for a profile. To avoid sending the mapped URL to an
unproxied window, the proxy prints it instead of passing it to a kept profile.

Wait for the Chrome output before navigating. The proxy checks that its own
Chrome has taken the expected directory. With a debug port, it also waits for
Chrome to announce the endpoint. With only a kept directory, Chrome requests
a unique startup URL on the proxy. This leaves the tab blank and does not
enable debugging or contact the mapped site. Chrome blocks HTTP navigation to
some ports, including 6000. If the proxy rejects your startup port, use
`--listen 127.0.0.1:0` to let the OS choose one.

::: warning Debugging port access
Any local process can control the browser through the debugging port. It can
read cookies and page content and navigate. Use the port only with dedicated
test profiles. Chrome binds the port to loopback, and the proxy never adds
`--remote-debugging-address`, even with `--allow-non-loopback`.
:::

- A kept directory holds session and clearance cookies for the mapped sites.
  Treat it like a credential store.
- The proxy rejects Chrome's and Chromium's default user data directories, such
  as `~/.config/google-chrome` or
  `~/Library/Application Support/Google/Chrome`. Chrome 136 and later ignore the
  debugging port there anyway. On macOS the proxy also refuses either option
  when a managed `UserDataDir` policy would override the test directory.
  Avoid trailing whitespace in directory names: Chrome trims it, so the proxy
  rejects such paths even when reached through a symlink.
- The dev CA trust from `ts dev proxy ca install` already covers a kept profile.
  The Linux user NSS database and the macOS login keychain apply to every Chrome
  profile.
- The proxy does not close a ready Chrome. Terminal Ctrl-C can also reach
  Chrome and close it. If Chrome stays open, its proxied requests will fail
  and its debugging port may still be active. Close the window yourself.

### Other examples

```bash
# Gated staging upstream, Firefox only:
ts dev proxy \
  -f www.example-publisher.com \
  -t staging.example.net \
  --rewrite-host \
  --basic-auth-file ./staging-creds.txt \
  --launch firefox

# Local instance over plain HTTP, no browser:
ts dev proxy \
  -f www.example-publisher.com \
  -t localhost:3000 \
  --upstream-plaintext
```

## The development CA

The proxy relies on a per-machine Certificate Authority that your browser must
trust. `ts dev proxy ca install` (in the quick start above) generates it if
needed and trusts it in one step, so you don't have to run the proxy first.
Running the proxy also generates the CA on first use, printing:

```
generated dev CA at ~/Library/Application Support/trusted-server/dev-proxy/ca-cert.pem
— run `ts dev proxy ca install` to trust it
```

The CA key is written with mode `0600` and, by default, is stored outside the
repository; it is never committed.

### Trust the CA on macOS (Chrome and Safari)

```bash
ts dev proxy ca install
```

This adds the CA to the macOS login keychain (no `sudo` required; prompts for
your login password). Chrome and Safari both consult the macOS keychain and
will trust the proxy's certificates immediately.

### Trust the CA on Linux (Chrome and Chromium)

Install NSS tools yourself if `certutil` is missing. Package names are
`libnss3-tools` on Debian/Ubuntu, `nss-tools` on Fedora, and `nss` on Arch.
The CLI never installs packages.

```bash
ts dev proxy ca install
ts dev proxy --map www.example.com=staging.example.com --launch chrome
```

`ca install` changes only your shared NSS database, not the system CA bundle.
Native Chrome/Chromium M146 and newer use
`$XDG_DATA_HOME/pki/nssdb`, or `~/.local/share/pki/nssdb` when XDG is unset or
empty. Without a legacy directory, `ca install` rejects a relative
`XDG_DATA_HOME`; unset it or use an absolute path. An existing `~/.pki/nssdb` takes precedence. If both directories exist,
only the legacy directory is selected. The command prints the exact destination.
Restart browsers after trust changes.

A temporary `--user-data-dir` does **not** isolate Chrome's CA trust. NSS trust
also affects other native Chrome/Chromium profiles for your user. The CLI records
every managed destination and certificate identity in `managed-nss-trust.json`
beside the CA, so uninstall still visits previous destinations after XDG or legacy
path selection changes. Keep this record and use the same `--ca-dir` when removing
trust. Do not move or edit the NSS stores or journal while trust is installed.

On Linux the default CA directory is
`$XDG_DATA_HOME/trusted-server/dev-proxy`, or
`~/.local/share/trusted-server/dev-proxy`. An absolute `XDG_DATA_HOME` also overrides
the CA location on macOS. Print the PEM path with `ts dev proxy ca path`.
Manual clients need no persistent browser trust:

```bash
curl --cacert "$(ts dev proxy ca path)" --proxy http://127.0.0.1:18080 https://www.example.com
```

Chrome discovery tries `google-chrome`, `google-chrome-stable`, `chromium`, then
`chromium-browser` on PATH. Firefox requires native `firefox` on PATH. Discovery
skips known Snap/Flatpak executable paths but does not inspect shell wrappers.
On Ubuntu, the transitional Firefox and Chromium packages can install launchers
such as `/usr/bin/firefox` or `/usr/bin/chromium-browser` that start Snap. Resolving
symlinks does not detect that redirection. Confirm that the selected launcher uses
a native installation; Snap/Flatpak wrappers are unsupported and may not honor the
supplied profile or trust configuration.

### Trust the CA in Firefox

Firefox does not reliably consult the macOS login keychain. When you use
`--launch firefox`, the proxy imports the CA into the temporary Firefox profile's
NSS database using `certutil`. `certutil` is not built into macOS — install it
with `brew install nss`, or the Linux package listed above. If import fails,
the proxy prints an error and skips Firefox launch. If you are pointing an existing Firefox profile at the
proxy manually, find its root directory in Firefox's `about:profiles` and replace
`<profile-directory>` below with that full path:

```bash
certutil -A -n "Trusted Server DEV-ONLY Proxy CA — DO NOT TRUST IN PRODUCTION" \
  -t "C,," \
  -i "$(ts dev proxy ca path)" \
  -d "sql:<profile-directory>"
```

`C,,` grants server-certificate CA trust, matching the temporary-profile import.

### Revoking trust when done

```bash
ts dev proxy ca uninstall
```

This removes managed trust from the macOS login keychain or recorded Linux NSS
databases. Run it when you are finished, because
the CA is trusted for ~10 years and its key sits on disk.

### Security note

The dev CA is a standing MITM capability on your machine. Its key (`ca-key.pem`)
must be treated like a credential:

- It is generated per-machine and never committed to the repository.
- The CA directory has mode `0700` and the key file `0600`.
- The CA CN is `Trusted Server DEV-ONLY Proxy CA — DO NOT TRUST IN PRODUCTION`.
- Trust it only on a development machine you control.
- Run `ca uninstall` when done; run `ca regenerate` to rotate.

## CA companion commands

```bash
ts dev proxy ca path        # print the CA certificate path
ts dev proxy ca install     # trust the CA (login keychain or user NSS)
ts dev proxy ca uninstall   # remove the CA from the trust store
ts dev proxy ca regenerate  # generate a new CA (invalidates prior trust)
```

`ca path` and `ca install` generate the CA if it does not exist yet, so they
work on a freshly cloned machine before the proxy has been run.

`ca regenerate` first removes managed persistent trust, then generates fresh
key material. Missing tools, failed queries or deletions, malformed journals,
and certificate identity conflicts abort rotation without changing the old CA
files. Fix the reported failure and retry; do not delete the journal to bypass it.
Run `ca install` afterward to trust the new CA.

Close launched browsers and stop running proxies **before rotating**. Removal does
not revoke manually imported copies, already-running Firefox temporary profiles,
or CA material already held by a running proxy. Remove external imports yourself.
A CA-directory lock serializes CA commands and initial loading. A second lock in
each shared NSS directory serializes `ts` trust changes across different CA
directories. Neither lock controls external browser or `certutil` writers.

All generated dev CAs share a subject name. Linux `ca install` queries NSS using
the CA file to export the matching-subject certificates, rather than reconstructing
other users' nicknames from NSS's display table. It rejects a different same-subject
certificate before import. Remove the first CA using its original `--ca-dir`, or
resolve an existing manual import, before installing a CA from another directory.
Reinstalling the identical certificate is supported.

A manual NSS nickname equal to the CA certificate's absolute path takes precedence
over the filename query. The CLI rejects that unrelated certificate without changing
trust. Remove the manual entry or reimport it under a different nickname before
retrying.

A manual nickname that visually imitates a managed `ts-dev-proxy-<hash>` entry,
for example by adding a trailing space, can still make NSS's padded listing
ambiguous. Such a collision stops the operation even if the exact managed nickname
is absent. Resolve the manual nickname collision before retrying; the CLI does not
interpret a failed named lookup as proof of absence.

Failed queries, failed exports, and invalid certificate output still stop the
operation. They are not treated as proof of absence or skipped with a warning.
Keep the CA files and journal, and use the command, database path, and NSS error in
the diagnostic to investigate. Check that `certutil` is installed and the reported
store is accessible. Retry a busy operation after the other process exits; an I/O
or unsupported-filesystem-lock error needs its underlying cause fixed instead.
For a damaged NSS store or a manual certificate conflict, coordinate recovery with
whoever manages that store before retrying. Do not delete unrelated certificates,
reset the database, or discard the journal to force rotation. Initializing a new
store may leave an empty database behind if installation later fails, but no
certificate is imported until the subject check succeeds.

## Host header behavior

The proxy sends the validated inbound browser authority as `X-Forwarded-Host`,
including any explicit browser port, and `X-Forwarded-Proto: https` because the
browser leg uses TLS. Trusted Server accepts these fields for public URLs and
trace Origin checks only when the upstream configures
[`[trusted_forwarder]`](./configuration.md#trusted-forwarder) and the proxy is
given the matching token through `--forwarder-secret-file`. The forwarded
hostname must also match `publisher.domain` or one of its subdomains. The upstream
routing `Host` remains a separate choice. Every adapter strips raw `Forwarded`,
`X-Forwarded-Host` and `X-Forwarded-Proto` fields before routing; unauthenticated
fields do not influence the public origin.

Without authenticated forwarding, first-party URLs use the upstream's runtime or
transport host and scheme. An Axum upstream reached over plain HTTP emits
`http://` first-party URLs even though the browser-to-proxy connection uses HTTPS.
Configuring `[trusted_forwarder]` alone does not change that; the proxy must also
supply the matching credential.

The selected host is syntax-validated before publisher processing, including
requests for assets that never reach a script rewriter. A malformed selected host
returns **400**, without falling back to a lower-priority source or reflecting the
rejected value. An empty `Host` instead uses URI authority (excluding userinfo),
and that fallback host is also validated. A non-text `Host` header is also
rejected. Requests with no host metadata retain the existing empty-host behavior.
Valid ports, bracketed IPv6, local hostnames, and ASCII underscores in host labels
are retained.

By default `Host: <FROM>` too. Fastly routes by SNI (`= TO`) and passes `Host`
through unchanged, so `Host: <FROM>` reaches the upstream — but the upstream still
has to be configured to accept it, which a dev or staging service usually isn't.

**Targeting a specific server by IP.** To point at a particular server or load
balancer — for example when the `TO` hostname isn't in DNS yet — keep `--to` a
hostname (so the TLS SNI and certificate stay valid) and pin its connection
address with `--resolve HOST:IP` (like curl's `--resolve`, repeatable):

```bash
ts dev proxy \
  --from www.example-publisher.com \
  --to ts.example-publisher.com \
  --resolve ts.example-publisher.com:192.0.2.10 \
  --launch chrome
```

The proxy dials `192.0.2.10` while the SNI stays `ts.example-publisher.com` and
the default `Host` stays `www.example-publisher.com`. The upstream must accept
that production Host; `X-Forwarded-Host` alone does not establish trust for URL
rewriting. With authenticated forwarding configured, Trusted Server uses the
browser's production origin for first-party URLs. This keeps the tool
self-contained — no `/etc/hosts` edit. (Pointing `--to` at a bare IP instead would make the SNI an IP,
which sends no SNI extension at all, so a host-routed endpoint serves its default
vhost.) Add `--insecure` if the endpoint serves a certificate that doesn't match
the hostname.

**Sending `Host: TO`.** If your upstream routes or validates on its _own_
hostname (e.g. a Fastly Deliver service that rejects an unconfigured `Host`), pass
`--rewrite-host` to send `Host: <TO>`. The proxy preserves every browser `Origin`
value on all routes, including trace Enable/End, publisher requests, and vendor
integration requests. Trusted Server validates the browser Origin against the
authenticated public origin when forwarding is configured.

> **Trusted Server upstreams.** Fastly, Axum, Cloudflare and Spin all use their
> runtime or transport origin without authenticated forwarding. With
> `--rewrite-host`, this commonly means first-party URLs use `TO`. Use the option
> when the upstream requires its own Host for routing or validation. Omit it when
> the upstream accepts `Host: <FROM>` and you need the production hostname; the
> scheme still follows the upstream transport.

The TLS SNI is always the `TO` host either way:

| Form             | `Host` header | `X-Forwarded-Host`               | TLS SNI   |
| ---------------- | ------------- | -------------------------------- | --------- |
| _(omitted)_      | `FROM`        | Browser authority, port included | `TO` host |
| `--rewrite-host` | `TO` host     | Browser authority, port included | `TO` host |

**Port handling:** with `--rewrite-host` and a non-default `TO` port (e.g.
`localhost:3000`), the port is included in the `Host` header but never in the SNI
(a bare hostname; a port in SNI is invalid).

## Authenticated forwarding

This feature requires a Trusted Server upstream with authenticated forwarder
support enabled. Provision the same secret in the server's trusted-forwarder
configuration and in a local file, using the authentication header
`x-ts-forwarder-auth`. The publisher hostname must be allowed by the server's
publisher domain configuration. The server consumes the credential before
routing or forwarding to publishers and vendors.

Configure the upstream application with this optional section:

```toml
[trusted_forwarder]
auth_header = "x-ts-forwarder-auth"
shared_secret = "trusted_forwarder_shared_secret"
```

`shared_secret` names a server secret-store key; provision that key with the
actual token bytes from the local file, excluding its line terminator. The publisher domain or its subdomains must
cover every mapped browser hostname. Omitting the section keeps the server's
default transport-origin behavior.

Generate a cryptographically random local token file, provision its token in the server secret store,
and pass only the file path to the proxy:

```bash
umask 077
openssl rand -hex 32 > ./forwarder-token.txt

ts dev proxy \
  --map www.publisher.example.com=trusted-server.example.com \
  --rewrite-host \
  --forwarder-secret-file ./forwarder-token.txt \
  --launch chrome
```

The file must contain at least 32 ASCII graphic bytes on one line, with an
optional single LF or CRLF terminator. Spaces, blank or extra lines, and non-ASCII
bytes are rejected. It is read once at startup. The token is redacted in debug
output and marked sensitive in the HTTP header value.

The token is sent to every mapped upstream, including mappings that are not
Trusted Server. Use only upstreams that should receive this credential. The proxy
warns at startup when the token can cross a plaintext or unverified TLS connection
to a destination not known to be loopback. Loopback IP literals and loopback
`--resolve` pins are exempt; an unpinned DNS name is not assumed to be loopback.
The warning leaves local container and other deliberate development mappings
available. Use verified upstream TLS when the connection leaves the machine.

The proxy removes incoming `x-ts-forwarder-auth` fields on mapped MITM requests,
including trailer declarations and streamed trailer fields, even when no
credential is configured. With the option enabled it stamps the
validated token after hop-by-hop sanitation, alongside the actual browser
`X-Forwarded-Host` and `X-Forwarded-Proto: https`. A missing, duplicate, malformed,
or conflicting Host/absolute-URI authority receives `400`; the proxy never
signs a guessed CONNECT host. Each request must match its own mapping.
Unmatched blind tunnels and plain HTTP forwarding keep their existing behavior.

Without the server opt-in, forwarded metadata does not establish a trusted
public origin. In particular, rewriting Host can change the origin Trusted Server
uses for public URLs and can make browser trace actions fail Origin validation.
Keep the credential file outside version control.

## Non-loopback listen

The proxy binds `127.0.0.1:18080` by default. A non-loopback `--listen` is
rejected unless you also pass `--allow-non-loopback`:

```bash
ts dev proxy \
  --map www.example-publisher.com=trusted-server-example.edgecompute.app \
  --listen 0.0.0.0:18080 \
  --allow-non-loopback
```

Even with `--allow-non-loopback`, unmatched `CONNECT` authorities are refused
(`403`) rather than blind-tunneled, so the proxy cannot act as an open CONNECT
proxy on the LAN. Injected forwarding credentials and Basic auth require a
loopback listener, even with `--allow-non-loopback`.

## All options

Read the complete option list from the installed version:

```bash
ts dev proxy --help
ts dev proxy ca --help
```

Proxy routing is flags-only. CA and Linux NSS paths honor HOME and absolute
XDG_DATA_HOME as described above. For certificate management, see
[CA companion commands](#ca-companion-commands).

## Browser details

| Browser | How the proxy is configured                                                                                                                                                                                                 | CA trust                                                |
| ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------- |
| Chrome  | Temp `--user-data-dir`, or the kept `--chrome-user-data-dir`; `--proxy-server="https=127.0.0.1:<port>"` (HTTPS only — plain HTTP goes direct); `--remote-debugging-port` with `--chrome-debug-port`                         | macOS login keychain or Linux user NSS via `ca install` |
| Firefox | Temp profile with `user.js` setting `network.proxy.ssl` (HTTPS only — `network.proxy.http` is unset so plain HTTP goes direct)                                                                                              | CA imported into the profile's NSS DB at launch         |
| Safari  | System PAC at `http://127.0.0.1:<port>/proxy.pac` via `networksetup` on the active network service, scoped to the configured `FROM` hosts; then opens Safari at the first rule's `FROM` URL; prior setting restored on exit | macOS login keychain via `ca install`                   |

Unlike Chrome/Firefox (which run in their own profile), Safari uses your
**system** proxy settings, so `--launch safari` sets the macOS auto-proxy on the
active network service (e.g. Wi-Fi) and then opens Safari at the `FROM` URL.

Changing the system network proxy requires admin, so `--launch safari` runs the
`networksetup` command under `sudo` — it prompts **once** for your password in
the terminal (only that command is elevated; the proxy keeps running as you). If
`sudo` is declined or there is no terminal (e.g. the proxy is backgrounded), it
prints the exact `networksetup` command and the System Settings path so you can
set the PAC manually. The change is system-wide (all apps) but PAC-scoped to the
`FROM` hosts, and — on a clean exit — only while the proxy runs. The prior setting — including
whether auto-proxy was enabled or disabled — is saved and restored. On a clean
exit (Ctrl-C) the restore uses `sudo` and may prompt once more if a long run
outlived the cached credential. After a hard kill (`SIGKILL`) the next
`ts dev proxy` run restores the leftover state non-interactively (`sudo -n`), or,
if it can't, keeps the saved state and prints the exact manual `networksetup`
command.

## Troubleshooting

Mapped HTTP/1.1 upstream connections are reused automatically. With debug
logging enabled, a clean shutdown prints an aggregate, redacted proxy metrics
summary that can help distinguish DNS, connection, TLS, and pool wait latency;
it never includes request URLs, headers, credentials, or certificate contents.

| Symptom                                                    | Cause                                                                                                                                                                                       | Fix                                                                                                                                                                                                                                                  |
| ---------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| "unknown domain" or `404` from upstream                    | The upstream service does not accept `Host: <FROM>` (the default). A domain can be active on only one Fastly service at a time, so you cannot add the production hostname to a dev service. | Use a Trusted Server Compute upstream (routes by SNI, not `Host`), or pass `--rewrite-host` to send `Host: <TO>`.                                                                                                                                    |
| Trace **Enable** / **End** returns `403` through the proxy | The upstream compares browser `Origin` with a transport origin changed by `--rewrite-host` or `--upstream-plaintext`, or the forwarding credential does not match.                          | Configure `[trusted_forwarder]` with `auth_header = "x-ts-forwarder-auth"` on the upstream and pass the matching `--forwarder-secret-file`; see [Authenticated forwarding](#authenticated-forwarding).                                               |
| Upstream returns `401`                                     | Upstream is behind Basic auth.                                                                                                                                                              | Pass `--basic-auth user:pass` or `--basic-auth-file ./creds.txt`.                                                                                                                                                                                    |
| Upstream unreachable (`502` / `503`)                       | Upstream service is down or the domain is not provisioned.                                                                                                                                  | Verify the upstream URL and its Fastly service health.                                                                                                                                                                                               |
| Browser shows an untrusted-certificate warning             | The dev CA is not trusted in the browser.                                                                                                                                                   | Run `ts dev proxy ca install` for Chrome and Safari. For Firefox, use `--launch firefox` (auto-imports when `certutil` is installed — `brew install nss`) or run `certutil` manually (see above). After `ca regenerate`, re-trust with `ca install`. |
| Listen address already in use                              | Another process holds port 18080.                                                                                                                                                           | Pass `--listen 127.0.0.1:18081` (or another free port).                                                                                                                                                                                              |
| `--listen` rejected as non-loopback                        | A non-loopback address was given without the required flag.                                                                                                                                 | Add `--allow-non-loopback`.                                                                                                                                                                                                                          |
| `Chrome is already using <dir>`                            | Another Chrome instance holds the `--chrome-user-data-dir` profile.                                                                                                                         | Quit that Chrome instance or pass another directory. Chrome can reuse a stale lock after the old process is gone.                                                                                                                                    |
| `--chrome-debug-port <port> is not available`              | Another process listens on that port.                                                                                                                                                       | Choose another port, or pass `--chrome-debug-port 0` and use the printed endpoint.                                                                                                                                                                   |
| `Chrome exited (...) before ...`                           | Chrome failed to start, for example without a display, or deferred to another Chrome that took the same profile first.                                                                      | Read Chrome's own output just above the error. Quit any other Chrome on that directory and retry.                                                                                                                                                    |

## Isolated Linux browser proof

After `cargo build_cli_linux`, run the disposable browser check from the repository
root. It requires an installed native Chrome/Chromium and `certutil`, but never
changes your real HOME, profiles, CA, or NSS databases.

```bash
python3 scripts/test-linux-dev-proxy-browser.py \
  --browser chromium --layout xdg --logs /tmp/ts-browser-proof
```

Repeat with `--layout default` and `--layout legacy` to check path selection.
The check uses browser HTTPS through the proxy to a local HTTP fixture. It verifies
missing trust fails, installed trust loads, revoked trust fails after restart,
and plain HTTP bypasses a stopped proxy. It never disables the browser sandbox or
bypasses certificate errors. This check does not prove Firefox or packaged-browser
support.

A second disposable check covers `--chrome-user-data-dir` and
`--chrome-debug-port`. It launches a headed browser, so it needs a display, and
runs with the `.tool-versions` Node:

```bash
node scripts/test-linux-dev-proxy-launch.mjs --browser chromium
```

It opens the local fixture through the printed DevTools endpoint and checks
that an in-use profile is refused, a cookie survives relaunch, Chrome still
answers CDP after SIGINT to the proxy alone, and a stale lock does not prevent
the next launch.

### Linux NSS trust regression tests

The real-NSS tests require `certutil` and OpenSSL. They use disposable HOME, CA,
and NSS paths and do not read or change the user's NSS database.

```bash
cargo test_cli_linux --test proxy_trust_linux -- --include-ignored
```

CI runs only the ignored tests with `-- --ignored` because its preceding
`cargo test` step already covers the other tests in this file.
