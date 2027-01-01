# `ts keys list` and `ts keys verify` design

> Implements [#1431](https://github.com/IABTechLab/trusted-server/issues/1431).
> Sibling of [#1430](https://github.com/IABTechLab/trusted-server/issues/1430)
> (`ts keys rotate` and `ts keys deactivate`, PR #1500), which lands first.
> `main` already contains it, and this branch has merged `main`, so it builds on
> that command's `KeysCommand`.

## Goal

Give operators CLI commands for the two request-signing routes that need no
credentials, which they reach with curl today:

- `GET /.well-known/trusted-server.json` publishes the active signing keys as
  a JWKS inside the discovery document. The key rotation guide has operators
  check it after a rotation, to confirm that partners can fetch the new key
  before the old one is deactivated.
- `POST /verify-signature` checks a signature over a payload under a kid.

```bash
ts keys list --service https://edge.example.com [--json]
ts keys verify --service https://edge.example.com \
  --kid <kid> --payload <payload> --signature <signature>
```

## Non-goals

- No signing, rotation or deactivation. Those come from #1430.
- No local signature verification. The CLI asks the service, so the answer
  reflects the keys the service actually holds.
- No change to either route or to any adapter.

## Affected components

Only the host-target `trusted-server-cli` crate and the operator docs change.
No adapter (Fastly, Cloudflare, Spin, Axum) changes. Every adapter registers
both routes through core, but only Fastly and Spin can read the signing stores
the routes need (see the [store inventory](../../guide/edgezero.md#store-inventory)).
On Cloudflare, and on Axum when signing is not enabled, `jwks_store` is
unsupported: discovery answers `500` and `/verify-signature` answers `verified: false` with
`internal verification error`. Axum with signing enabled fails at startup
instead. The commands report those answers as errors (exit `2`); they do not
make signing work there. There is no new runtime
configuration and no new store.

## Design

### Shared transport (`commands/keys/mod.rs`)

Both subcommands send one request through a private `send` helper:

- **No credentials.** Neither command reads `TRUSTED_SERVER_ADMIN_PASSWORD` or sends an
  `Authorization` header or cookie. Tests assert this.
- **Service URL checks.** `url_guard::service_endpoint` calls
  `url_guard::service_base_url`, the same check that `ts keys rotate`,
  `ts keys deactivate` and `ts cache purge` use through `AdminClient`: HTTPS,
  with plain HTTP only for loopback hosts (`127.0.0.0/8`, `::1`, `localhost`),
  no userinfo, and no path, query or fragment. It then sets the endpoint path,
  so trailing slashes do not matter. HTTPS also matters without credentials, because the commands
  report what the service answered, and a forged answer in transit would
  mislead the operator.
- **JSON headers.** Both requests send `Accept: application/json`, and the
  verify request also sends `Content-Type: application/json`.
- **No redirects.** A redirect means the service is misconfigured, and
  following it would report on a different host than the operator named.
- **30-second timeout, 10 seconds of it to connect.** The connect limit is
  `AdminClient`'s, so a stalled TCP or TLS handshake fails early.
- **Response bodies capped at 1 MiB of decoded bytes.** The check counts
  decoded chunks rather than trusting `Content-Length`, so neither a chunked
  nor a gzip body gets past it. If the cap is reached, the command fails, the
  error names the endpoint, status and limit, and nothing is written to stdout.
- **Error bodies are escaped.** A non-success body is decoded leniently,
  trimmed and passed through `escape_terminal_text` before it reaches stderr.
  A successful body must be valid UTF-8, or the command fails; it is then left
  byte for byte, for `--json` and for parsing.

### `ts keys list`

1. `GET <service>/.well-known/trusted-server.json`.
2. A non-success status is an error. A 404 adds a hint to check that
   `--service` names a Trusted Server deployment. A 500 adds a hint to check
   the service's `jwks_store`.
3. The body must parse as a discovery document (`jwks.keys`). This holds even
   with `--json`, so a script never mistakes an error page for keys.
4. Default output: one line per key with `kid`, `kty` and `crv` separated by
   tabs, each passed through `escape_terminal_text`. A missing field prints
   `<no kid>` or `-`. An empty key set prints
   `no active signing keys are published`.
5. `--json` prints the document exactly as received, byte for byte, without
   adding a trailing newline.

`--json` is meant for piping into another program such as `jq`, so it does not
escape control characters. The `--help` text and the key rotation guide say
so. The default table output is the one for reading in a terminal.

### `ts keys verify`

1. `POST <service>/verify-signature` with
   `{"payload", "signature", "kid"}` as JSON. `payload` is the signed message
   itself, not an encoding of it, because the service verifies its UTF-8
   bytes. `--kid`, `--payload` and `--signature` accept values that start with `-`.
2. A non-success status is an error.
3. The response must parse as `{verified, kid, message, error?}`. Every field
   the service controls is escaped before it is printed.
4. `verified: true` prints `verified: signature is valid for kid <kid>`.
   `verified: false` prints `not verified: <message> for kid <kid>`,
   followed by ` (<error>)` when the service sends one, and exits `1`. The service folds an unknown kid, a malformed signature and an
   unreadable signing store into one sanitized `internal verification error`.
   That answer means the check did not complete, so the CLI treats it as an
   error (exit `2`) and lists all three possible causes instead of echoing the
   string.

### Exit codes

| Code | Meaning                                                                                                                                |
| ---- | -------------------------------------------------------------------------------------------------------------------------------------- |
| `0`  | Success. For `verify`, the service reported the signature valid.                                                                       |
| `1`  | `verify` only: the service completed the check, and the signature did not verify.                                                      |
| `2`  | Error: unsafe URL, unreachable service, non-success status, oversized, non-UTF-8 or unexpected body, or `internal verification error`. |

A script can tell "signature is bad" (`1`) from "could not ask" (`2`).

## Consent and privacy

None. Neither route handles user data or consent signals. The commands send
no credentials, and the payload goes only to the service the operator names,
over HTTPS outside loopback.

## Failure handling

Every failure is a controlled CLI error with exit `2` and no partial stdout:
an invalid or unsafe URL, a connection failure or timeout, a redirect, a
non-success status, a body over 1 MiB, a successful body that is not valid
UTF-8, a body that does not parse, or `internal verification error` from
`/verify-signature`. `run_verify` and `run_list` only return the error;
`main.rs` maps every error to exit `2`.

`/verify-signature` rejects a request body over 4096 bytes with `413`, so a
long `--payload` fails as a non-success status. The CLI does not check the
size itself, so the limit stays defined in one place.

## Compatibility and rollout

The commands are new and additive. Existing deployments need no change, since
both routes are already registered on every adapter. The key rotation guide's
"confirm the new key is published" step now uses `ts keys list` in place of
curl, next to `ts keys rotate` from #1430. The API and error references now
show the payload as the raw signed message. They wrongly said base64 before.

## Testing

- Unit tests: rendering, including escaping of all three columns; verify
  interpretation of the success and failure lines, including escaping; and the
  `service_endpoint` URL rules in `url_guard::tests`.
- `tests/keys_cli.rs` runs the compiled `ts` binary against a local fixture
  server. It checks request method, path, headers and body, the absence of
  credentials, the output and exit codes, and escaped error bodies. It also
  checks the 1 MiB cap with fixed-length, chunked, gzip-expanded and error
  bodies, and that gzip and chunked documents under the cap still list.

## Review log

- Round 1 (Claude Code, Sonnet, fresh session): checked each code claim against
  the source and found nothing blocking. Found that `service_endpoint` is not
  shared with `ts cache purge` (only its transport rule is), that Axum with
  signing enabled fails at startup instead of answering `500`, and that the
  `413` limit on `/verify-signature` bodies and the `main.rs` exit-`2` mapping
  were unstated. Corrected the URL checks and adapter impact, and added both to
  Failure handling.
- Round 2 (Claude Code, Opus, fresh session): rechecked the code claims and the
  key rotation guide and CHANGELOG against the spec, and found nothing
  blocking. Found that the `not verified` line omits the appended
  ` (<error>)` and that the JSON request headers were unstated. Added both.
  Confirmed the `413` against `read_request_body` and `error.rs`.
