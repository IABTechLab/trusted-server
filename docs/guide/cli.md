# Trusted Server CLI

Prebuilt release binaries must pass the [release verification procedure](/guide/release-verification) before execution or deployment. That guide lists the Linux/macOS baselines and the manual Fastly route that preserves verified wasm bytes.

The Trusted Server CLI binary is `ts`. It is a host-target operator tool for
configuration, page audits, and EdgeZero-backed lifecycle commands.

## Command index

The table summarizes native `--help` output on Linux and macOS. Platform-only
commands are shown explicitly.

| Command                          | Availability  | Summary                                                                                          | Usage                                                                                                          |
| -------------------------------- | ------------- | ------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------- |
| `ts`                             | Linux + macOS | Trusted Server CLI                                                                               | `ts <COMMAND>`                                                                                                 |
| `ts active-version`              | Linux + macOS | Print the currently active deployment version for a target adapter                               | `ts active-version --adapter <ADAPTER> --service-id <SERVICE_ID>`                                              |
| `ts audit`                       | Linux + macOS | Browser-backed page and ad-template audits                                                       | `ts audit [COMMAND]`                                                                                           |
| `ts audit ad-templates`          | Linux + macOS | Verify configured ad-template slots against live page evidence                                   | `ts audit ad-templates <COMMAND>`                                                                              |
| `ts audit ad-templates generate` | Linux + macOS | Scrape a live page's GPT slots and update the config's `[creative_opportunities]` slots in place | `ts audit ad-templates generate [OPTIONS] <URL>`                                                               |
| `ts audit ad-templates verify`   | Linux + macOS | Verify ad-template slots for one or more live URLs                                               | `ts audit ad-templates verify [OPTIONS] <URLS>...`                                                             |
| `ts audit generate`              | Linux + macOS | Bootstrap a draft Trusted Server config + JS asset audit from a live page                        | `ts audit generate [OPTIONS] <URL>`                                                                            |
| `ts audit page`                  | Linux + macOS | Audit a single page and print a read-only summary                                                | `ts audit page [OPTIONS] <URL>`                                                                                |
| `ts auth`                        | Linux + macOS | Sign in / out / status against an `EdgeZero` adapter                                             | `ts auth <COMMAND>`                                                                                            |
| `ts auth login`                  | Linux + macOS | Sign in (`wrangler login` / `fastly profile create` / `spin cloud login`)                        | `ts auth login --adapter <ADAPTER>`                                                                            |
| `ts auth logout`                 | Linux + macOS | Sign out (`wrangler logout` / `fastly profile delete` / `spin cloud logout`)                     | `ts auth logout --adapter <ADAPTER>`                                                                           |
| `ts auth status`                 | Linux + macOS | Show the current session (`wrangler whoami` / `fastly profile list` / `spin cloud info`)         | `ts auth status --adapter <ADAPTER>`                                                                           |
| `ts build`                       | Linux + macOS | Build the project for a target adapter                                                           | `ts build --adapter <ADAPTER> [ADAPTER_ARGS]...`                                                               |
| `ts cache`                       | Linux + macOS | Shared template cache commands                                                                   | `ts cache <COMMAND>`                                                                                           |
| `ts cache purge`                 | Linux + macOS | Purge cached templates and tagged origin responses through a deployed service's admin endpoint   | `ts cache purge [OPTIONS] --service <SERVICE>`                                                                 |
| `ts config`                      | Linux + macOS | Trusted Server app-config commands                                                               | `ts config <COMMAND>`                                                                                          |
| `ts config ad-templates`         | Linux + macOS | Diagnose server-side ad-template configuration and path matching                                 | `ts config ad-templates <COMMAND>`                                                                             |
| `ts config ad-templates check`   | Linux + macOS | Assert that a page path or URL matches the expected slot set                                     | `ts config ad-templates check [OPTIONS] <--expected-slot <ID>\|--expect-no-slots> <PATH_OR_URL>`               |
| `ts config ad-templates explain` | Linux + macOS | Explain why a page path or URL would or would not run the ad stack                               | `ts config ad-templates explain [OPTIONS] <PATH_OR_URL>`                                                       |
| `ts config ad-templates lint`    | Linux + macOS | Validate ad-template config and summarize deploy-time implications                               | `ts config ad-templates lint [OPTIONS]`                                                                        |
| `ts config ad-templates match`   | Linux + macOS | Show creative opportunity slots matching a page path or URL                                      | `ts config ad-templates match [OPTIONS] <PATH_OR_URL>`                                                         |
| `ts config diff`                 | Linux + macOS | Diff `trusted-server.toml` against the live `EdgeZero` config                                    | `ts config diff [OPTIONS] --adapter <ADAPTER>`                                                                 |
| `ts config gc`                   | Linux + macOS | Reclaim orphaned chunk entries leaked from prior oversized pushes                                | `ts config gc [OPTIONS] --adapter <ADAPTER>`                                                                   |
| `ts config init`                 | Linux + macOS | Initialize a Trusted Server config file from the example template                                | `ts config init [OPTIONS]`                                                                                     |
| `ts config push`                 | Linux + macOS | Push `trusted-server.toml` as a blob envelope through `EdgeZero`                                 | `ts config push [OPTIONS] --adapter <ADAPTER>`                                                                 |
| `ts config validate`             | Linux + macOS | Validate `edgezero.toml` and the typed Trusted Server config                                     | `ts config validate [OPTIONS]`                                                                                 |
| `ts deploy`                      | Linux + macOS | Deploy the project through a target adapter                                                      | `ts deploy [OPTIONS] --adapter <ADAPTER> [-- <ADAPTER_ARGS>...]`                                               |
| `ts dev`                         | Linux + macOS | Local developer tools (e.g. the macOS-only production-hostname proxy)                            | `ts dev`                                                                                                       |
| `ts dev proxy`                   | macOS only    | Run the local production-hostname dev proxy (macOS only)                                         | `ts dev proxy [OPTIONS] [COMMAND]`                                                                             |
| `ts dev proxy ca`                | macOS only    | Manage the per-machine dev CA                                                                    | `ts dev proxy ca <COMMAND>`                                                                                    |
| `ts dev proxy ca install`        | macOS only    | Add the CA to the OS trust store (macOS login keychain)                                          | `ts dev proxy ca install`                                                                                      |
| `ts dev proxy ca path`           | macOS only    | Print the per-machine CA certificate path                                                        | `ts dev proxy ca path`                                                                                         |
| `ts dev proxy ca regenerate`     | macOS only    | Regenerate the per-machine CA (invalidates prior trust)                                          | `ts dev proxy ca regenerate`                                                                                   |
| `ts dev proxy ca uninstall`      | macOS only    | Remove the CA from the OS trust store                                                            | `ts dev proxy ca uninstall`                                                                                    |
| `ts ec`                          | Linux + macOS | Edge Cookie identity diagnostics through a deployed service's admin routes                       | `ts ec <COMMAND>`                                                                                              |
| `ts ec eids`                     | Linux + macOS | Preview which configured partners would match `ts-eids` and SharedID cookie values               | `ts ec eids [OPTIONS] --service <SERVICE> <--ts-eids <TS_EIDS>\|--shared-id <SHARED_ID>>`                      |
| `ts ec show`                     | Linux + macOS | Show the identity-graph record stored for an EC ID and its auction EID preview                   | `ts ec show [OPTIONS] --service <SERVICE> <EC_ID>`                                                             |
| `ts healthcheck`                 | Linux + macOS | Probe a deployed version until it reports healthy                                                | `ts healthcheck [OPTIONS] --adapter <ADAPTER> --domain <DOMAIN> --service-id <SERVICE_ID> --version <VERSION>` |
| `ts keys`                        | Linux + macOS | Rotate, deactivate, list and verify a deployed service's request-signing keys                    | `ts keys <COMMAND>`                                                                                            |
| `ts keys deactivate`             | Linux + macOS | Deactivate a request-signing key, optionally deleting it from storage                            | `ts keys deactivate [OPTIONS] --service <SERVICE> --kid <KID>`                                                 |
| `ts keys list`                   | Linux + macOS | List the active signing keys a service publishes in its discovery document                       | `ts keys list [OPTIONS] --service <SERVICE>`                                                                   |
| `ts keys rotate`                 | Linux + macOS | Generate a new request-signing key and make it the current key                                   | `ts keys rotate [OPTIONS] --service <SERVICE>`                                                                 |
| `ts keys verify`                 | Linux + macOS | Ask a service whether a signature over a payload verifies under a key                            | `ts keys verify --service <SERVICE> --kid <KID> --payload <PAYLOAD> --signature <SIGNATURE>`                   |
| `ts prebid`                      | Linux + macOS | Trusted Server Prebid commands                                                                   | `ts prebid <COMMAND>`                                                                                          |
| `ts prebid client`               | Linux + macOS | Generate a local external Prebid client bundle and update config metadata                        | `ts prebid client [OPTIONS]`                                                                                   |
| `ts prebid server`               | Linux + macOS | Configure and operate a self-hosted Prebid Server deployment                                     | `ts prebid server [OPTIONS] <COMMAND>`                                                                         |
| `ts prebid server inspect`       | Linux + macOS | Inspect local Trusted Server configuration without modifying it or contacting AWS                | `ts prebid server inspect [OPTIONS]`                                                                           |
| `ts prebid server check`         | Linux + macOS | Validate declared PBS inputs and regional YAML merges locally, without AWS access                | `ts prebid server check [OPTIONS] --deployment <DEPLOYMENT>`                                                   |
| `ts prebid server status`        | Linux + macOS | Read EC2 infrastructure status, not PBS health or the installed release                          | `ts prebid server status [OPTIONS] --deployment <DEPLOYMENT>`                                                  |
| `ts prebid server secrets`       | Linux + macOS | Manage values for existing, explicitly declared Secrets Manager secrets                          | `ts prebid server secrets [OPTIONS] <COMMAND>`                                                                 |
| `ts prebid server secrets set`   | Linux + macOS | Write a complete JSON credential payload; does not deploy or rotate partner credentials          | `ts prebid server secrets set [OPTIONS] --deployment <DEPLOYMENT> --region <REGION> <BIDDER>`                  |
| `ts provision`                   | Linux + macOS | Provision platform resources through a target adapter                                            | `ts provision [OPTIONS] --adapter <ADAPTER>`                                                                   |
| `ts rollback`                    | Linux + macOS | Roll a service back to a previously active deployment version                                    | `ts rollback [OPTIONS] --adapter <ADAPTER> --service-id <SERVICE_ID> --version <VERSION>`                      |
| `ts serve`                       | Linux + macOS | Serve the project locally through a target adapter                                               | `ts serve --adapter <ADAPTER>`                                                                                 |

## Install from source

`cargo install-cli` builds `ts` from source. The resulting local binary is not
covered by the release attestation. Operators who need an attested CLI should
download the matching `ts-<target>` release asset, verify it with the documented
`gh attestation verify` and `gh release verify-asset` commands in the
[release verification guide](/guide/release-verification), and install that
verified file.

From the repository root, install the `ts` binary with the workspace Cargo alias:

```bash
cargo install-cli
```

The alias runs `cargo install --path crates/trusted-server-cli --bin ts --locked --force`.
Because it does not pass an explicit `--target`, Cargo builds the CLI for your
current host platform. The binary is installed into Cargo's bin directory,
usually `~/.cargo/bin`; make sure that directory is on your `PATH`.

For example, add Cargo's bin directory to your current shell session:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
```

Verify the install:

```bash
ts --help
```

## Common workflow

```bash
ts config init
# Edit trusted-server.toml
ts config validate
ts auth login --adapter fastly
ts provision --adapter fastly
ts config push --adapter fastly
ts serve --adapter fastly
```

For Axum, follow [Getting started, Option B](./getting-started#option-b-—-axum-server):
`ts config push --adapter axum --local` writes the local config map beneath the
manifest's `.edgezero` directory. Export `EDGEZERO__ADAPTER__CONFIG_DIR` pointing
there, a writable `EDGEZERO__ADAPTER__DATA_DIR`, and the referenced
`EDGEZERO__SECRETS__*` values before `ts serve --adapter axum` in the same shell.
Serve inherits those inputs and runs the manifest's serve command (the repository
uses `cargo run -p trusted-server-adapter-axum`). It does not publish config,
load `.env` files, or generate secrets. Restart after changing config or secrets.
Pair push’s `--manifest` with serve’s `EDGEZERO_MANIFEST` when selecting a custom
manifest; derive the prepared config directory from that same manifest. The
quickstart pins both selectors to the repository manifest.

## Configuration commands

Create a starter Trusted Server config:

```bash
ts config init
```

`config init` accepts `--app-config <path>` and the compatibility alias
`--config <path>`.

Validate a local config before pushing it to platform storage:

```bash
ts config validate
```

Push Trusted Server config through EdgeZero:

```bash
ts config push --adapter fastly
```

`config validate`, `config diff`, and `config push` use EdgeZero's typed
app-config loader. By default that loader applies `TRUSTED_SERVER__...`
environment overlays before validation, comparison, and blob creation. The
overlay only overrides leaves already present in the TOML; add newly introduced
fields to existing configs before relying on their overrides. Pass `--no-env`
for file-only operation. See [Configuration](/guide/configuration#environment-variable-overrides-typed-cli)
for migration and rollback guidance.

`config diff`, `config push --dry-run`, and the confirmation preview shown by
`config push` render resolved app-config values. Store-backed secret fields are
key names at this stage, but deliberately inline values such as
`trusted_client_ip.shared_secret` can appear verbatim. Use `--no-diff` for a
push when terminal output or CI logs are not an approved place for inline
configuration secrets; `--no-diff` does not change validation or publication.

`config push` publishes a single EdgeZero `BlobEnvelope` containing the validated
Trusted Server settings JSON. This blob model is intentional because full
Trusted Server configs can exceed Fastly limits when split into one config-store
entry per setting.

Reclaim orphaned chunk entries leaked from prior oversized pushes:

```bash
ts config gc --adapter fastly
```

Without `--yes`, `config gc` only previews: it reports what it would delete and
deletes nothing. `--dry-run` states that intent explicitly and conflicts with
`--yes`. To actually delete, pass `--yes` together with `--older-than <window>`
(`s`/`m`/`h`/`d` suffixes, e.g. `7d`; a bare number means seconds):

```bash
ts config gc --adapter fastly --yes --older-than 7d
```

`config gc` sweeps every root in the selected physical store, so `--older-than`
is a safety assertion about the whole store: nothing in it changed within the
window and no writer is targeting it. Unlike the other `config` subcommands,
`gc` never loads the typed app config; its `--no-env` flag instead ignores
`EDGEZERO__STORES__CONFIG__<ID>__NAME` when resolving which physical store to
sweep, and `--store <id>` overrides the manifest's config-store id outright.
Both change which store gets swept, so on a destructive run check the store id
`gc` reports before passing `--yes`.

### Diagnose ad-template configuration

The static `ts config ad-templates` commands evaluate local configuration
without launching a browser:

| Command                                  | Purpose                                                                   |
| ---------------------------------------- | ------------------------------------------------------------------------- |
| `lint`                                   | Summarize configuration and report invalid slot page patterns.            |
| `match <path-or-url> [--details]`        | List matching slots; `--details` includes divs, paths, formats/providers. |
| `check <path-or-url> --expected-slot ID` | Assert the exact matching slot set; repeat `--expected-slot`.             |
| `check <path-or-url> --expect-no-slots`  | Assert that no slots match.                                               |
| `explain <path-or-url>`                  | Print every runtime ad-stack gate and its final yes/no verdict.           |

`check --allow-extra-slots` permits matches beyond the repeated
`--expected-slot` values. It conflicts with `--expect-no-slots`.

`explain` models a GET navigation with consent allowed by default. Use
`--method <METHOD>`, `--non-navigation`, `--prefetch`, `--bot`, or
`--consent-denied` to model another request. Provider configuration is printed
as a separate advisory; it does not change the runtime gate verdict.

Every `ts config ad-templates ...` and `ts audit ad-templates ...` command
accepts the same config-location flags:

| Flag                  | Behavior                                                                      |
| --------------------- | ----------------------------------------------------------------------------- |
| `--app-config <PATH>` | Read this app config instead of deriving `<app.name>.toml` from the manifest. |
| `--manifest <PATH>`   | Read this manifest; defaults to `edgezero.toml`.                              |
| `--no-env`            | Disable `TRUSTED_SERVER__...` overlays for read-only commands.                |

The mutating audit generator always edits file-backed values and never writes
environment-only overlays into TOML, including during `--dry-run`.

For CI-oriented assertions, exit code 0 means the assertion passed, 1 means the
command ran and found drift (`config ad-templates check` or audit verification
with `--strict`), and 2 means argument parsing, configuration, browser launch,
or another tool operation failed.

`ts keys verify` follows the same convention: 0 means the service reported that
the signature verified, 1 means it checked the signature and it did not verify,
and 2 means the check could not be made (the service was unreachable, answered
with an error status, or answered `internal verification error`).

## Lifecycle commands

Lifecycle commands delegate to the selected EdgeZero adapter:

```bash
ts auth login --adapter fastly
ts build --adapter fastly
ts provision --adapter fastly
ts deploy --adapter fastly
ts serve --adapter fastly
```

`ts deploy` accepts `--staging` (Fastly only) to build and upload a staged
draft version cloned from the active one instead of activating a production
deploy. Adapter passthrough arguments must now follow a `--` separator; unknown
flags before `--` (including the renamed-away `--stage`) are rejected at parse
time rather than forwarded. This is a change: passthrough args previously
worked without the separator, so existing runbooks and CI jobs that pass
adapter flags directly need the `--` added. Trusted Server declares Config, KV,
and Secret Stores, so EdgeZero treats every Fastly deploy as managed and
requires a verified application release root via `--application-release`; a
bare `ts deploy --adapter fastly` without a release is accepted only for
store-free applications.

`ts build`, `ts serve`, and `ts deploy` find the manifest in this order: the
file `EDGEZERO_MANIFEST` names, the nearest `edgezero.toml` in the working
directory or one of its parents, and then the nearest `edgezero.toml` under
the workspace root. Two manifests equally near the working directory are an
error. A managed deploy rejects a manifest outside the release root, so set
`EDGEZERO_MANIFEST` to the release's own manifest.

**Before the first managed Fastly deploy**, provision the selected physical
Config Store and push a base document with no platform destinations. For a
fresh staging store, run the staging push below **before** deploying, with
the same physical store selector in the deployment environment. The CLI needs
to read and verify the linked document even when event delivery is off.
A missing document or denied read blocks publication. Only enable destinations
after the compatible version with its endpoints is serving.

Serialize pushes, deploys, rollbacks and endpoint changes for the affected
service and stores across environments. Fastly checks and writes are separate
operations: a concurrent push can invalidate a rollback check. Before rolling
back, restore an older-compatible document in the target's store and wait for
propagation. See [auction telemetry](/guide/telemetry) for the full drill.

Managed deployment also requires a nonempty `FASTLY_API_TOKEN` in the process
environment; signing in with `ts auth login` or a Fastly CLI profile alone
does not supply the token used by the adapter's direct API calls. Export the
token before running:

```bash
EDGEZERO_MANIFEST="<release-root>/edgezero.toml" \
  ts deploy --adapter fastly --service-id <service-id> --application-release "<release-root>" --staging
EDGEZERO_MANIFEST="<release-root>/edgezero.toml" \
  ts deploy --adapter fastly --service-id <service-id> --application-release "<release-root>" -- --comment "release"
```

`<release-root>` is an extracted immutable application release. Build the
application CLI and Fastly package, then use EdgeZero's
`package-application-release-fastly` action to assemble the release archive.
The `deploy-fastly` action consumes that prebuilt archive, verifies and extracts
it, selects the manifest, and supplies the release root. See EdgeZero's GitHub
Actions deployment guide (`docs/guide/deploy-github-actions.md` in the EdgeZero
repository) for the producer and consumer workflow.

A staged deploy selects the physical Config Store from the staging environment
and links it to the staged version under the logical store ID. The staged
runtime reads the `<logical-store-id>` key from that store. It does not copy
the production config blob there. Use the following commands for the base
config and for subsequent updates. When enabling destinations, set
`FASTLY_SERVICE_ID` or the service ID in the selected Fastly manifest, and
verify the staged config before probing. Use the direct CLI for enabled pushes.
EdgeZero's `config-push-fastly` action clears `FASTLY_SERVICE_ID` and cannot
override the bundled service ID. If you use that action, run the release's CLI
directly for enabled pushes, passing the publisher's service ID, token and
physical store selector in its environment. The environment ID **must match**
any ID in the selected `fastly.toml`. For a different service, supply
`--manifest` pointing to a separate publisher `edgezero.toml` with the same
logical stores and a local adapter manifest whose `service_id` matches or is
omitted. Do not edit the immutable release. Use that same manifest for diff.

```bash
EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME=<staging-config-store> \
  ts config push --adapter fastly --staging
EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME=<staging-config-store> \
  ts config diff --adapter fastly --staging
```

The config key is fixed on Fastly: production, staging, and local Viceroy all
read `<logical-store-id>`. `--staging` does not choose a different store or
key: the physical store is whatever `EDGEZERO__STORES__CONFIG__<ID>__NAME`
resolves to in the shell or deploy job that runs the push, falling back to the
logical ID when it is unset. If production and staging select the same
physical Config Store, a staged push overwrites the production entry and
production instances load it on their next start. Give staging its own
physical Config Store and set its selector explicitly when pushing, as the
commands above do.

`--staging` on `config push` / `config diff` writes and compares the
`<logical-store-id>` key in the physical store selected by the current
environment. It is mutually exclusive with `--key`, and on Fastly any `--key`
other than the logical store ID is rejected for every target, staged or not.

Inspect and verify deployments with the deploy lifecycle commands. All three are
Fastly-only — the axum, cloudflare, and spin adapters reject them:

```bash
# Capture the production rollback target BEFORE deploying: after a deploy this
# prints the NEW version, and Fastly keeps no record of which version was live
# before it, so the target is then unrecoverable.
ts active-version --adapter fastly --service-id <service-id>

# Probe a deployed version until it reports healthy. `<version>` is the version
# the deploy activated; pass `--service-id` to `ts deploy` and it emits that as
# a machine-readable `version=<N>` line.
ts healthcheck --adapter fastly --service-id <service-id> \
  --version <version> --domain edge.example

# Re-activate the version captured before the deploy
ts rollback --adapter fastly --service-id <service-id> \
  --version <bad-version> --rollback-to <previous-version>
```

Capture the rollback target before mutating production with
`ts active-version`, or use an orchestration layer that captures the same
previous-version value before deployment. `ts deploy` cannot reconstruct that
value after the active version changes.

`healthcheck` probes `/` by default (`--path` overrides) and makes 3 total
attempts — not 3 retries after a first try — with a 5 second delay between
attempts and a 10 second per-attempt timeout (`--retry`, `--retry-delay`,
`--timeout`). With `--staging` it resolves the staged version's IP from the
service id and probes that instead of the production endpoint.

`rollback` cannot infer the production rollback target: Fastly exposes no
metadata to tell a previously live version from a staged one, so pass the
version to re-activate via `--rollback-to`. With `--staging`, it deactivates
the staged `--version` instead and needs no `--rollback-to`.

## Audit a public page

`ts audit` loads a public page in a fresh headless Chrome/Chromium session,
collects rendered JavaScript asset evidence, detects known Trusted Server
integrations, and writes local draft artifacts.

Chrome or Chromium must be installed locally. The command checks common PATH
names and standard macOS/Linux install locations.

```bash
ts audit generate https://publisher.example
```

By default, the command writes:

| File                  | Purpose                                                                  |
| --------------------- | ------------------------------------------------------------------------ |
| `js-assets.toml`      | JavaScript asset inventory, detected integrations, counts, and warnings. |
| `trusted-server.toml` | Draft Trusted Server config based on the starter template and final URL. |

The generated config is a draft. Review it, replace placeholders/secrets, adjust
publisher-specific settings, then run:

```bash
ts config validate
```

The draft also fills `[integrations.js_asset_proxy]` with disabled third-party
script candidates from the audit. These entries are inventory only: they do not
register routes or rewrite HTML until you set
`integrations.js_asset_proxy.enabled = true` and change individual
`assets[].proxy` values to `"enabled"` or `"blocked"`. Some candidates may be
runtime-injected scripts; JS Asset Proxy only rewrites matching script `src` URLs
present in HTML processed by Trusted Server.

When the page runs Prebid.js, the audit reads `userSync.userIds` from each
initialized Prebid global after the page settles and maps the configured entry
names to module stems through the checked-in `user_id_modules.json` registry.
For example, `sharedId` and its `pubCommonId` alias both become
`sharedIdSystem`. The draft writes the sorted, deduplicated stems to
`user_id` under `[integrations.prebid.bundle.modules]` for `ts prebid client`,
and the summary prints a `Prebid User ID modules` line. Only entry names are
read; ID values, `params`, and `storage` settings stay in the page. A vendor
script or an EID source alone does not select a module.

| Page state                                                   | Draft `user_id`                                |
| ------------------------------------------------------------ | ---------------------------------------------- |
| At least one configured name is in the registry              | Mapped stems; other names listed in a comment  |
| `userSync.userIds` is an empty list                          | Not written; reported as an empty list         |
| Only unregistered names are configured                       | Not written; the names are listed in a comment |
| Prebid not initialized, unreadable, or `userIds` not yet set | Not written; a comment and the summary say why |

With several Prebid globals, a problem with one of them, such as an unreadable
global or an empty list beside another global's names, does not stop the
selection. The draft and the summary line note it instead.

When `user_id` is not written, `ts prebid client` uses its curated default
preset. The audit does not enable Prebid, add `managed_user_ids`, or fill the
required `bidder` list; add the publisher's bidder adapters before running
`ts prebid client`. The audit reads only the main frame, and configuration set
only after a later user action is not observed. The audit never writes
`user_id = []`: Prebid.js ignores an empty list and keeps modules from earlier
`setConfig` calls running. A non-empty list also keeps earlier modules unless
it sets `retainConfig: false`, and the audit sees only the latest call, so check
the written list against the publisher's setup.

While `[integrations.prebid]` is enabled, an entry whose URL matches Prebid
`script_patterns` cannot be `"enabled"`; keep it `"disabled"` so Prebid
intercepts the script, or set it to `"blocked"`.

The audit also extracts the public lockr app ID from rendered page metadata:

```html
<meta name="lockr-signin-app_id" content="example-app-id" />
```

It trims the `content` value and records the first nonempty ID as `lockr_app_id`
in `js-assets.toml`, alongside the metadata source evidence. If the page contains
distinct nonempty IDs, the artifact includes a warning but retains the first ID.
The draft config fills the template's `[integrations.lockr].app_id` but explicitly
sets `enabled = false`. Missing or empty IDs are not populated; detected lockr
remains on the manual-review path.

Finding an ID does not verify SDK/API behavior on another serving domain. If
Trusted Server serves a hostname that is not registered with lockr, set
`origin_override` to the publisher's authorized, registered origin. Enable lockr
on a staging service and complete the
[Lockr verification checks](/guide/integrations/lockr#verification) before enabling
it in production. The checks require the integration's routes to be enabled.

If a config already exists, avoid overwriting it:

```bash
ts audit generate https://publisher.example --no-config
```

Use custom output paths when reviewing artifacts first:

```bash
ts audit generate https://publisher.example \
  --js-assets audit/js-assets.toml \
  --config audit/trusted-server.toml
```

Use `--force` only when replacing existing output files is intentional:

```bash
ts audit generate https://publisher.example --force
```

The legacy `ts audit <url>` form remains a compatibility alias for artifact
generation. New automation should use `ts audit generate <url>`.

## Generate ad-template slots from a live site

`ts audit ad-templates generate <url>` discovers the publisher's ad slots and
rewrites the `[creative_opportunities]` slot array in `trusted-server.toml` in
place, preserving every other section and comment. It shows the change and asks
before writing; see [Confirming the write](#confirming-the-write).

```bash
ts audit ad-templates generate https://publisher.example/
```

It samples the site rather than a single page. Ad slots repeat per site
section, so the crawl is sized by the publisher's taxonomy — a dozen sections —
not its catalogue:

1. Load the requested page and read its links and, from `robots.txt`, its
   sitemap.
2. Group both into candidate sections, keeping one landing page and one article
   per section.
3. Load those pages, recording each slot's div, sizes, and GAM ad-unit path.
4. Reconcile every slot across the pages it appeared on.
5. Infer a `{section}` ad-unit template if the evidence proves one.
6. Verify the result loads, show the change, and write it once confirmed.

### What it writes

Given a site whose ad units track the section, the run produces:

```toml
[creative_opportunities]
gam_network_id = "99999"
section_root = "homepage"
section_segment = 0

[[creative_opportunities.slot]]
id = "ad-header-0"
div_id = "ad-header-0"
gam_unit_path = "/{network_id}/example/{section}"
page_patterns = ["/", "/deals", "/deals/*", "/news", "/news/*"]
formats = [{ width = 728, height = 90 }]
```

Each section contributes **two** patterns. `*` crosses `/` in this glob
dialect, so `/news/*` matches `/news/a/b` but not the bare `/news` landing
page; emitting only the star form would drop the landing page from the slot.

Sizes are unioned across pages, so a format that renders only on articles
survives alongside the homepage's.

### When it keeps literal paths, and when it refuses

A wrong ad-unit template makes the publisher bid against inventory that does not
exist, so the command prefers a narrow literal path over a plausible guess.

| Situation                                                                               | Result                                                                                                                                                                                                                        |
| --------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Only one page was crawled                                                               | Literal path. One observation cannot distinguish a literal from a template.                                                                                                                                                   |
| The ad unit never varied by section                                                     | Literal path.                                                                                                                                                                                                                 |
| A section's slug is not derivable from its URL (`/site-news` requesting `.../sitenews`) | The slot is omitted; the note lists the ad-unit paths it used and says none generalized.                                                                                                                                      |
| No crawled page lacked a section segment, so `section_root` is unwitnessed              | No template is written and the reason names the crawl gap. A slot that merely never appears on the root (a sidebar, an in-article unit) still templates, borrowing the `section_root` another slot witnessed; a note says so. |
| Two path segments could both be the section                                             | No template; the ambiguity is reported.                                                                                                                                                                                       |
| The ad unit varies by device, geo, or anything the URL cannot supply                    | The refused slot is omitted and the reason is written as a note.                                                                                                                                                              |
| Crawled pages report different GAM network ids                                          | The run fails; the pages are not one property.                                                                                                                                                                                |
| More than a quarter of crawled pages return no slots                                    | The run fails. That is the signature of bot protection serving challenge pages, and writing from it would silently narrow the slot set.                                                                                       |
| Several live elements normalize onto one div-id prefix                                  | The whole group is omitted, on every page of the crawl. A prefix resolves to at most one element and the exact ids change per render; the prefix is named in a note.                                                          |
| A per-render token sits before the placement part of a div id                           | The slot is omitted from a single observation and the family prefix is named in a note; no stable prefix identifies one element.                                                                                              |
| A crawled page redirects off the audited origin                                         | The page is skipped on that profile, its path is named in a note, and it stops counting toward profile coverage. There is no override for generation; another site's evidence is never folded into the config.                |

Every run checks that the config it produced still loads before replacing the
file, and `--dry-run` runs the same check — a clean preview is evidence the
config loads, not just that it parses. Dry-run stdout is a zero-context unified
diff containing only the managed creative-opportunity fields; notes and refusal
reasons go to stderr, so unrelated config and secrets are not printed. Crawl
progress also goes to stderr, one line per phase and page — for example
`Auditing desktop [2/17]: /news`. Progress renders the path only, never the
origin, userinfo, query, or fragment, and there is no flag to suppress it. A
`--dry-run` that changes nothing says so on stderr too, leaving stdout an empty
diff.

### Confirming the write

A run that would change the config never writes it silently. After the crawl
and the load check, the command prints the target path and the same
managed-field diff that `--dry-run` prints, then asks:

```text
Apply these changes to trusted-server.toml? [y/N]
```

Only `y` or `yes` (any case) applies the change. Anything else — an empty line,
`n`, or end of input — leaves the file untouched and exits with an error, so a
chained step such as `&& ts config push` does not run against a config that was
not regenerated. With `--replace`, a warning that unobserved slots and
hand-written slot fields will be discarded appears before the question. The
preview, warning, and prompt all go to stderr, so stdout carries only the final
`Wrote ...` line. Page-supplied text in the preview is shown with control and
bidirectional-override characters escaped, so they cannot reorder or hide lines
of the diff you are approving. When the candidate uses a `{section}`
template, the preview warns before the question that a template-aware binary
must be deployed before the config is pushed. The note saying the config now
uses a template is printed only once such a config is written, previewed with
`--dry-run`, or already in place.

| Situation                                       | Result                                                                                   |
| ----------------------------------------------- | ---------------------------------------------------------------------------------------- |
| Managed fields unchanged                        | Says so on stderr; no prompt, and the file is not rewritten.                             |
| `--dry-run`                                     | Prints the diff on stdout; never prompts or writes.                                      |
| stdin and stderr are terminals                  | Previews the diff and asks; the default answer is no, and a decline exits with an error. |
| stdin or stderr is not a terminal, no `--yes`   | Previews the diff on stderr, then fails without writing.                                 |
| `--yes`                                         | Previews the diff on stderr and writes without asking.                                   |
| The file changed during the crawl or the prompt | Refuses to overwrite it; re-run against the current file.                                |

`--yes` is the opt-in for automation and cannot be combined with `--dry-run`.
A useful pattern is to review a `--dry-run` first, then apply it:

```bash
ts audit ad-templates generate https://publisher.example/ --dry-run
ts audit ad-templates generate https://publisher.example/ --yes
```

The second run crawls again, so its result can differ from the preview when the
live site changes in between; its own stderr preview shows what was written.

Unlike the prompt's preview, the `--dry-run` diff on stdout is printed verbatim
so it stays usable as a diff, and page-supplied control or bidirectional
characters are not escaped. Review it through a viewer that shows them, such as
`cat -v`, or rely on the escaped preview at the prompt.

### Bounding and steering the crawl

```bash
# Cover more of a large site.
ts audit ad-templates generate https://publisher.example/ --max-sections 20 --max-pages 41

# Audit exactly one page, as earlier releases did.
ts audit ad-templates generate https://publisher.example/ --max-pages 1

# Trigger lazy-loaded inventory on every crawled page.
ts audit ad-templates generate https://publisher.example/ --scroll

# Set the patterns yourself; this disables pattern inference entirely, and the
# run fails outright if any slot's template had to borrow section_root.
ts audit ad-templates generate https://publisher.example/ \
  --page-pattern '/' --page-pattern '/news' --page-pattern '/news/*'

# Preview without writing.
ts audit ad-templates generate https://publisher.example/ --dry-run

# Apply without the confirmation prompt (CI, scripts).
ts audit ad-templates generate https://publisher.example/ --yes
```

Re-running merges into the existing slots: a slot seen again keeps its
hand-tuned fields and gains this run's patterns and newly observed formats, and
a hand-written `gam_unit_path` template is preserved. A configured `div_id` is
matched exactly when the crawl observed that exact id; it is treated as a
runtime prefix only when it was never observed as a literal element, so a
configured `ad-sidebar-1` no longer absorbs a discovered `ad-sidebar-10` — the
sibling is appended as its own slot, and when the parent carried a floor price,
targeting, or provider settings, a stderr note names the split because the new
slot does not inherit them. A prefix that does claim several
discovered divs is named in a stderr note, because the runtime resolves a
prefix to at most one element. `--replace` discards existing slots instead,
which also discards any template you wrote by hand; the confirmation prompt
warns about this before asking.

`--scroll` performs the same deterministic stepped scroll on every page and
device profile after the initial settle, then waits for the page to settle again
before collecting evidence. It is opt-in because it increases crawl time, ad
requests, and publisher-page side effects.

During a normal merge, configured slots missing from the current crawl are
preserved and named in a stderr note. Absence is not proof that a slot is stale:
the crawl may have missed a page type, device target, or lazy-loaded placement.
Review coverage and re-run with `--scroll` when appropriate. Only use
`--replace` when intentionally pruning every slot the run did not rediscover.

A slot that never appeared without a section segment can borrow a
`section_root` witnessed by another slot only while its patterns are derived
from the paths where it was observed. If `--page-pattern` would override those
patterns, generation fails and names the affected div ids; remove the explicit
patterns so the safe per-slot patterns can be derived.

A merge refuses to change the section policy that preserved `{section}` slots
were written against. If the config has a non-empty `section_root`, an inferred
root or segment mismatch fails and asks for `--replace` as an explicit
migration. An explicitly configured `section_segment` is preserved even when
`section_root` is unset. When the root is unset and the segment is either unset
or agrees with inference, the first merge adopts the inferred root and makes
the otherwise unloadable `{section}` config valid.

Locale-prefixed sites are inferred at their observed section depth. Only real
ISO 639-1 language codes are read as a locale prefix, so a two-letter _section_
root such as `/tv` or `/us` keeps sections at the first segment. For
example, `/en/news/story` can produce `section_segment = 1`; generated patterns
retain the locale prefix (`/en/news` and `/en/news/*`). The crawler never
invents an unwitnessed locale or section.

Behind bot protection, pass a valid clearance cookie. The crawl reuses one
browser session, so clearance earned on the first page carries to the rest, and
`--page-delay-ms` spaces the requests — an unpaced crawl is both discourteous to
the origin and likelier to be challenged partway through:

```bash
ts audit ad-templates generate https://publisher.example/ \
  --cookie '<NAME>=<VALUE>' --page-delay-ms 1500
```

Some origins refuse a headless browser outright regardless of the cookie.
`--headful` runs a visible one, which is also the quickest way to _see_ whether
a challenge is being shown:

```bash
ts audit ad-templates generate https://publisher.example/ --headful
```

### Sites behind a consent platform

Publishers gate slot definition behind their consent platform, and the audit
runs in a throwaway browser profile with no consent cookie. Left alone, such a
site defines no slots at all and looks identical to a site with no ad stack.

The crawl therefore answers the two IAB interfaces every compliant platform
exposes — TCF v2 and US Privacy — as a consenting, out-of-scope reader, before
any page script runs. This changes only what the audit browser sees; it does not
affect the publisher's own readers. Pass `--no-assume-consent` to observe the
un-consented page instead.

When a page still yields no slots, the run reports GPT's observable state —
whether the library reached `apiReady`, how many queued commands never drained,
how many scripts ran. An empty slot registry has several very different causes,
and that line distinguishes them.

### Auditing a production hostname served locally

`ts dev proxy` serves a production hostname from a local Trusted Server.
Auditing through it keeps the page's origin, cookie scope, and any origin checks
in the ad stack matching production rather than `localhost`:

```bash
ts dev proxy --map www.publisher.example=127.0.0.1:7676 --upstream-plaintext --rewrite-host

ts audit ad-templates generate https://www.publisher.example/ \
  --browser-proxy 127.0.0.1:18080 --danger-accept-invalid-certs
```

`--danger-accept-invalid-certs` covers the proxy's MITM certificate when the
throwaway browser profile does not trust its CA; installing that CA
(`ts dev proxy ca`) is preferable. Against a real origin the flag is dangerous —
the audit sends any `--cookie` session upstream and treats the response as
evidence, so an invalid certificate could mean an impersonator is both
harvesting the session and fabricating the result.

Note that a local Trusted Server injects its own configured slots into the page,
so a run through the proxy can rediscover config it already has. Slot ids that
are absent from the current config are the publisher's own.

### Slots that change div id on every render

Some ad stacks build div ids from a per-render token, so one placement arrives
under a new id on every page. Those ids match nothing at runtime, so the run
declines to write them and reports the group instead:

```text
note: skipped 3 slot(s) that look like one placement under a per-render div id
      on `/123456789/publisher/overlay` (ex_slot_a1_overlay_1, …);
      they share the prefix `ex_slot`. Add it once by hand with a div_id prefix
      that is stable across renders
```

This particular group is detected by evidence, not by recognising token shapes:
candidates share an ad-unit path and formats, and what separates a fragmented
placement from two legitimate siblings on one unit is co-occurrence — real
siblings appear together on a page, fragments never do. (A single id whose
per-render token sits _before_ the placement part is refused on shape alone,
from one observation, as the table above notes.) The suggested prefix is a
starting point only, not written as a `div_id`, because it reaches only as far
as the observed tokens happen to agree.

### Checking for a device split

Publishers often serve a different ad unit per device
(`/network/desktop/news` against `/network/mobile/news`). A desktop-only crawl
cannot see that — it infers a template correct for desktop and silently wrong
for every mobile impression.

```bash
ts audit ad-templates generate https://publisher.example/ --profiles desktop,mobile
```

Each page is loaded once per profile. Where the profiles disagree, the slot is
omitted and the diagnostic explains the conflicting paths. The generator does
not fall back to a fabricated default ad unit.

### Deploy ordering for templated config

> **A config containing `section_root` or `section_segment` is not
> rollback-safe.** These keys are rejected outright by a Trusted Server binary
> that predates ad-unit templating, and the rejection fails the _entire_
> configuration load — not just the ad-template section — so every route serves
> an error. This is a full-site outage, not a degraded ad stack.

When a run reports that it wrote a `{section}` template:

1. Deploy the template-aware binary **first**.
2. Then `ts config push`.
3. Do **not** roll that binary back while the config is live.

A run that did not template writes neither key, and leaves the config exactly as
rollback-safe as it was.

### Audit safety defaults

Every `ts audit` browser session validates TLS certificates. This matters
because `--cookie` sends a real session to the origin and the page's own
response becomes the audit's evidence, so a certificate-invalid host could both
harvest the session and fabricate what the audit reports. Override only for a
host you control with a known self-signed certificate:

```bash
ts audit page https://staging.publisher.example --danger-accept-invalid-certs
```

`ts audit ad-templates verify` matches configured slots against the
**post-redirect** path, so it refuses a redirect that leaves the requested
origin rather than accepting another site's evidence as verification. Allow it
for a known redirect between your own properties (for example apex to `www`):

```bash
ts audit ad-templates verify https://publisher.example/ --allow-cross-origin-redirect
```

Verification accepts multiple URLs and reuses one browser/profile. Add
`--strict` to return exit 1 when a confirmable slot is missing or partially
confirmed, and `--json` for the stable machine-readable report. Video- and
native-only slots are reported as `unconfirmable`; that records a checker
limitation and does not fail strict mode. A live out-of-page slot with no sizes
against banner-configured formats is reported `partial` and does fail strict
mode. `--scroll` enables the optional second evidence phase and labels evidence
first seen after the deterministic scroll.

Browser-backed ad-template generation and verification share `--chrome`,
`--headful`, `--browser-proxy`, `--no-assume-consent`, `--scroll`,
`--settle-quiet-ms`, `--settle-max-ms`, and `--danger-accept-invalid-certs`;
`--scroll` runs the same deterministic scroll pass in both, and in verification
it additionally labels the second evidence phase. Verification also accepts
`--browser-profile desktop|mobile`; generation uses `--profiles desktop,mobile`
to compare both profiles. `--cookie NAME=VALUE` is repeatable and creates
host-only, root-path cookies; HTTPS targets also mark them Secure. Verification
refuses cookies when URLs span multiple origins. The quiet settle window must
not exceed the maximum.

Generation shares one `--settle-max-ms` budget across the initial settle,
optional post-scroll settle, and GPT registry wait. The clock starts after
navigation, immediately before the initial settle; scrolling also consumes the
remaining budget. GPT polling receives the remaining budget or a minimum of
`--settle-quiet-ms` plus two 250ms poll intervals, whichever is greater. One
interval lets an already-stable registry establish a repeated reading; the
other leaves time to confirm the completed dwell before the deadline. Later
slot batches or slow browser reads can still prevent a full dwell, in which
case generation returns the latest non-empty registry with a partial-evidence
warning. The minimum allowance adds at most the quiet window plus 500ms to the
shared settle allowance.

GPT polling precedes metadata extraction, so those reads cannot consume its
budget. DOM and network evidence reflect the page after the GPT wait. If the
budget is spent before post-scroll settling, generation reports that the wait
was skipped and post-scroll evidence may be missing. Navigation and browser
operations have their own timeouts, and scrolling or an in-flight operation can
finish after the settle budget, so this is not a total page deadline. Two
consecutive empty GPT polls end the wait early regardless of the budget; slots
registered later may be missed. Increasing `--settle-max-ms` can help when a
non-empty registry does not stabilize, but on continuously busy pages initial
settling can still consume the entire shared budget, leaving GPT only its
minimum polling allowance.

Verification applies `--settle-max-ms` separately to its initial and optional
post-scroll settle phases. It performs no GPT wait: its evidence collector is
injected ahead of publisher scripts and records each slot as it is defined.

`ts audit` is not an EdgeZero adapter command. It has no `--adapter` option and
it does not provision resources, push config, build, deploy, or contact platform
APIs.

## Generate an external Prebid bundle

`ts prebid client` builds the local external Prebid browser bundle configured in
`trusted-server.toml`.

> This command was previously `ts prebid bundle`. Update scripts and runbooks to
> use `ts prebid client` with the same arguments. The old spelling is retired and
> is not accepted as an alias.

```toml
[integrations.prebid.bundle.modules]
bidder = ["rubiconBidAdapter", "kargoBidAdapter"]
user_id = ["sharedIdSystem"]
analytics = ["atsAnalyticsAdapter"]
```

Module values are exact upstream Prebid filename stems without `.js`. The
`bidder` list is required and cannot be empty. Omit `user_id` to use the curated
default preset, or set it to `[]` to select none. Omitted and empty `analytics`
lists both select no analytics adapters.

Run the command after installing JS dependencies:

```bash
cd crates/trusted-server-js/lib && npm ci
cd ../../..
ts prebid client
```

By default, generated artifacts are written to `dist/prebid/`. The versioned
manifest records effective module selections, bidder and analytics runtime
codes, the content-addressed filename, SHA-256, and SRI. The command copies the
hash and SRI into `integrations.prebid` only after the generator and manifest
both pass validation.

Upload the generated JavaScript file yourself, set `external_bundle_url` to its
HTTPS asset URL, and include that host plus any redirect targets in
`proxy.allowed_domains` before running `ts config validate` or `ts config push`.

Use custom paths when needed:

```bash
ts prebid client --config publisher-a.toml --out build/prebid
```

`ts prebid client` is local-only. It has no `--adapter` option and does not
upload, provision, deploy, or push config.

## Operate a self-hosted Prebid Server

The experimental `ts prebid server` namespace supports four bounded operations:

- `inspect` reads selected local Trusted Server configuration.
- `check` validates a deployment descriptor and regional configuration locally.
- `secrets set` writes one approved value to an existing AWS Secrets Manager secret.
- `status` reads declared EC2 infrastructure state, not PBS health or readiness.

AWS operations require AWS CLI v2 on `PATH`; `inspect` and `check` do not contact
AWS. Add `--json` anywhere under `ts prebid server` for machine-readable output.
Failures use exit code 2, including incomplete `status` reports that still write
partial JSON to stdout.

### Deployment descriptor and bindings

Pass an explicit `--deployment <file>`; there is no automatic discovery or
production default. This fictional descriptor is suitable only for local checks:

```yaml
schema_version: 1
environment: sandbox
runtime: ec2-compose
aws:
  account_id: '123456789012'
  profile: pbs-sandbox
pbs:
  config: pbs.yaml
  image: registry.example.com/pbs@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  bindings: bindings.json
regions:
  us-east-1:
    instance_ids:
      - i-0123456789abcdef0
    overrides: east.yaml
```

Version 1 requires an explicit environment, `ec2-compose` runtime, 12-digit AWS
account ID, AWS CLI profile, digest-pinned image, baseline YAML path, and nonempty
region map. Environment and bidder identifiers use letters, digits, underscores,
and hyphens; profile names may also contain periods. Instance IDs are optional,
but `status` needs explicitly listed instances to report infrastructure health.
Regional override paths and `pbs.bindings` are optional. Omit bindings when no
host secrets are needed.

Paths resolve relative to the descriptor. Unknown schema fields, duplicate YAML
keys, tags, and implicit YAML merge keys are rejected. Regional mappings merge
recursively over the baseline; sequences and scalars replace whole values. The
CLI validates in memory and writes no rendered files.

The binding file is a JSON or YAML mapping keyed by bidder identifier. Each
entry requires:

- `verified_image`, exactly matching the descriptor's image.
- `source`, an HTTPS reference used by the operator to verify the mapping.
- `secrets`, a complete Secrets Manager ARN for each descriptor region, matching
  its account and region. Each secret must belong to only one bidder binding.
- `keys`, mapping credential names to an environment variable `env`, a YAML path
  array `pbs_path`, and optional `required`, which defaults to true.

For example, a key mapping can be:

```json
{
  "api_key": {
    "env": "PBS_ADAPTERS_EXAMPLEBIDDER_API_KEY",
    "pbs_path": ["adapters", "examplebidder", "api_key"],
    "required": true
  }
}
```

Bindings support string-valued credentials. Environment variables and YAML
destinations must not conflict across bindings or with values already present in
the resolved YAML. These are operator-supplied mappings, not a verified adapter
catalog. `check` does not validate the complete upstream PBS schema, verify
bidder authorization, retrieve secrets, pull images, or prove application health.

### Secret-write safeguards

`secrets set` replaces the complete JSON value of an existing declared secret.
It does not create secret metadata, deploy PBS, refresh a container, or rotate a
bidder's credential. Use a trusted host and short-lived AWS credentials. Obtain
separate approval for each target and value write.

Before writing, the CLI verifies the account through STS, describes the declared
secret, rejects replicas and secrets scheduled for deletion, and checks both the
selected profile's and default AWS CLI history settings. History must be disabled
or unset. Provider stderr is withheld and configured API endpoint overrides are
disabled.

Interactive use reads JSON in a hidden terminal prompt and requires typing
`yes`. For approved automation, use `--file <path>` or `--stdin` with `--yes` and
an explicit `--request-token <UUID>`. The payload must contain only declared keys,
include required nonempty string values, and fit the Secrets Manager size limit.
Duplicate keys and non-string values are rejected.

Secret contents do not enter arguments or reports. The AWS request goes through a
tool-owned temporary file, owner-only on Unix, removed on normal success and
error paths. Abrupt termination can leave that file behind; Windows temporary-file
ACLs have not been verified. Operator-provided input files are never deleted.
Input-file errors print the full escaped path to stderr, including under `--json`.
Keep sensitive directory and partner names out of public logs.

A successful write reports its version identifier, not runtime readiness. A failed
or unverifiable response means the outcome may be uncertain. Preserve the request
UUID and input. Reuse that UUID only with the original identical payload; use a
new UUID only for a separately intended update. Do not retry changed values under
the same UUID. `--yes` authorizes only this write, not deployment or future writes.

See the
[experimental PBS command reference](https://github.com/IABTechLab/trusted-server/blob/main/crates/trusted-server-cli/README.md)
for complete binding fixtures, command examples, and remaining runtime limits.
