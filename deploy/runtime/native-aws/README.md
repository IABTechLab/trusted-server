# Native AWS runtime wrapper

This is the existing demo's runtime wrapper, separate from the source-built
native image. Build at the repository root and supply two explicit digest
references: `TS_NATIVE_PROVIDER_IMAGE` supplies the application binary and input
manifest; `TS_NATIVE_RUNTIME_IMAGE` supplies the Debian 13 runtime. The wrapper
neither builds TS nor provisions infrastructure. An accepted reference must name
the image whose inputs and runtime checks were actually reviewed; syntax alone
is not qualification. Build with BuildKit: only BuildKit reads the
Dockerfile-specific `Dockerfile.dockerignore`, which admits just the entrypoint.

The `ts.native.provider-image` and `ts.native.runtime-image` labels record the
two input digests, not the whole image. The build updates and installs Debian
packages from the mirror at build time, so two builds from the same inputs can
differ. Review and deploy the built wrapper image by its own digest.

For the [unified AWS example](../../examples/native-aws-workload/README.md), the
provider binary must include
`aws-appconfig-agent,aws-secrets-manager,geo-cloudfront,aws-dynamodb-ec`. The
wrapper does not compile or enable those providers. Published `[ec.storage]`
selects the logical `trusted_server_kv` store; the store-binding TOML this
wrapper publishes carries its `aws-dynamodb-records` connector.

CI does not build this image. The native container workflow builds only the
root `Dockerfile`, and the `repository scripts` job in `format.yml` runs `entrypoint.sh` on
the host with a stub application and checks this `Dockerfile` as text. Before
a deployment first uses a wrapper image, build it from the reviewed provider and
runtime digests, run it as UID 10001 with a read-only root filesystem and a
writable `/run/trusted-server`, and check that `/health` answers and that
SIGTERM stops the application.

The image runs as UID/GID 10001. `/run/trusted-server` must be an owned,
writable private mount. Its declared volume does not establish ownership on an
ECS task volume; that remains a deployment check. Keep the root filesystem
read-only and provide required writable temporary storage when selecting that
runtime mode.

`TS_NATIVE_BINDINGS_TOML` and `TS_NATIVE_GEO_PROFILE_TOML` are inputs of this
wrapper only, outside the application's `TRUSTED_SERVER__` naming rule. The
wrapper publishes their contents as files and hands the application only the
file pointers `EDGEZERO__STORE_BINDINGS_FILE` and
`TRUSTED_SERVER__NATIVE_GEO_PROFILE_FILE`, then unsets both inputs.

`TS_NATIVE_BINDINGS_TOML` contains provider identifiers/references, never secret
values. The entrypoint publishes it as a literal 0600 file under the private
runtime directory and requires `EDGEZERO__STORE_BINDINGS_FILE` to name that
published file. Optional `TS_NATIVE_GEO_PROFILE_TOML` is published the same
way. Empty explicitly selected Geo input fails rather than selecting Off. With
no profile content, inherited pointers cannot enable Geo. The application owns
validation of both formats.

For shared EC records, the application declares the stable layout itself before
EdgeZero prepares `kv.trusted_server_kv`; no environment switch selects it, and
the wrapper does not infer anything from the binding file.
Published application configuration then selects `ec.storage.provider="records"`
and logical `store="trusted_server_kv"`, while the native binding selects
`aws-dynamodb-records` or `celld-records`. Endpoint, table/namespace and access
configuration belong to the binding, not to `ec.storage` or image arguments.
The obsolete `TRUSTED_SERVER__EC_RECORDS_ENABLED` and
`TRUSTED_SERVER__EC_DYNAMODB_ENABLED` switches are no longer read: the app
ignores both, and setting either selects nothing.

After publication the wrapper removes those input-content variables and any
task-supplied local-provider directories, then execs the application. The
wrapper supports remote config and secret stores only. It never sources or
evaluates TOML. SIGTERM reaches the application directly. AWS credentials and
referenced secret values belong to the selected runtime providers, not build
arguments or public examples.

```mermaid
flowchart TD
    A[Reviewed native binary image] --> C[Separate runtime wrapper]
    B[Explicit Debian runtime image] --> C
    C --> D[Publish literal private provider files]
    D --> E[Exec native TS and forward signals]
```

Run the retained local publication and signal tests with the repository Node:

```sh
node --test deploy/runtime/native-aws/test-entrypoint.mjs
```

These tests do not establish that a selected binary/runtime image combination,
ECS volume, IAM role or live front door has been qualified. No cloud operation
or live input change belongs to this review unit.
