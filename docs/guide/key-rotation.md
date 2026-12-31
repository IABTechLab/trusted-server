# Key Rotation

Use `ts keys rotate --service` on [Fastly](#prerequisites). On Axum,
Cloudflare and Spin, [publish a keyring](#operator-managed-keyring) with
`ts keys rotate --keyring`. Their admin write routes return `501`.

Rotation switches signing to a new Ed25519 key while the previous key
remains active for verification. Deactivation removes a key from discovery
and verification, even if its stored material remains. Rotate before retiring
the current key. These commands leave the Edge Cookie passphrase unchanged.

## Operator-managed keyring

Upgrade every instance to a compatible reader before selecting this mode.
Rename any ordinary secret reference to `request_signing_keys` first. That
name is reserved case-insensitively even when signing is disabled.

Prepare this app configuration for the cutover. Publish the secret before
activating the configuration. A missing or invalid selected secret prevents
readiness. Spin never falls back to its old keys in this mode.

```toml
[request_signing]
enabled = true
keyring = true
config_store_id = "jwks_store"
secret_store_id = "signing_keys"
```

Keep one private file per deployment outside the checkout. Serialize the
whole deployment including retries. The CLI locks an adjacent file during
the update and publisher call only. Keep both files private (mode 600),
without symlinks or hard links. Protect backups like the live secret.

```bash
# Only for a new deployment
umask 077
install -d -m 700 "$HOME/.example-signing"
ring="$HOME/.example-signing/keys.json"
ts keys rotate --keyring "$ring" --init --kid key-a
```

### Publish and reload

Without `--publish-with`, the command stages the file locally. Save one of
the following scripts as `$HOME/.example-signing/publish`, make it executable
with `chmod 700`, and set `publisher="$HOME/.example-signing/publish"`.
The CLI runs this program directly with the entire JSON secret on stdin
and suppresses its output. Keep tracing and secret logging off.

**Cloudflare** — run from the directory containing the deployment's
configured `wrangler.toml`. Check the target account and Worker first.

```sh
#!/bin/sh
exec wrangler secret put request_signing_keys
```

**Axum or Spin** — for a local service using environment variables, select
the appropriate line below. This writes a private, single-line environment
file for the service launcher. For another Axum secret provider, import the
same bytes as `request_signing_keys` in its default secret store.

```sh
#!/bin/sh
set -eu
umask 077
name=EDGEZERO__SECRETS__REQUEST_SIGNING_KEYS
# For Spin replace the line above with
# name=SPIN_VARIABLE_V_TRUSTED_X5FSERVER_X5FSECRETS_V_REQUEST_X5FSIGNING_X5FKEYS
target="$HOME/.example-signing/service.env"
tmp=$(mktemp "$target.XXXXXX")
trap 'rm -f "$tmp"' EXIT
{
  printf '%s=' "$name"
  cat
  printf '\n'
} > "$tmp"
mv "$tmp" "$target"
```

Publish the staged file with `"$publisher" < "$ring"`. If the CLI reports
that it saved the file but publication failed, fix the publisher and repeat
that exact stdin command. Repeating rotation would generate another key.
If the local file is lost, recover the latest verified secret before further
changes. Restoring an older version can reactivate retired keys.

For **every** change, pause signing traffic before publication. Activate
the prepared configuration on first use. Confirm the new Worker version
has rolled out, or restart each local service with the updated environment.
For the example file, use Bash to preserve the JSON quotes in the service
launcher before starting the process.

```bash
IFS= read -r binding < "$HOME/.example-signing/service.env" || exit 1
export "$binding"
```

### Rotate and retire

1. Check readiness and [discovery](./api-reference#get-well-known-trusted-server-json)
   on each instance. Expect only active public JWKs. Retain a test payload
   and signature from `key-a`. Resume traffic once verifier caches refresh.
2. Pause signing, rotate and publish, then reload as above.

   ```bash
   ts keys rotate --keyring "$ring" --kid key-b --publish-with "$publisher"
   ```

3. Check that discovery includes both IDs and a test outbound request uses
   `key-b`. [Verify](./api-reference#post-verify-signature) both signatures
   and check that a changed payload fails. Wait for downstream caches to
   refresh before resuming traffic. During a rolling update, older readers
   cannot verify the new key.
4. Once all signers use `key-b` and outstanding signatures from `key-a` have
   expired, pause signing and retire `key-a`.

   ```bash
   ts keys deactivate --keyring "$ring" --kid key-a --publish-with "$publisher"
   ```

5. Reload and refresh caches. Check that discovery shows only `key-b`, its
   signature verifies and the old signature fails. Resume traffic. After
   the retention period, repeat the deactivation command with `--delete`
   and confirm permanent removal (`--yes` for automation). Follow the same
   publication and reload procedure. Manage backup retention separately.

Permanent deletion also removes the ID from the keyring. If you rotate again
on the same day, the automatic date-based ID can be reused. Choose a fresh
`--kid` so a verifier cannot mistake a cached public key for the new one.

### Migrate an existing Spin deployment

Keep `keyring = false` to continue using KV and per-key variables. To switch,
freeze writes and record discovery and a valid test signature. Instead of
`--init`, build a private, compact JSON file from the existing active keys.
Set `version` to the number `1`, `current` to the existing `current-kid`, and
`keys` to an array containing one object per active ID. Each object has
`kid`, `active` (boolean true), and `seed` (the original 32-byte Ed25519 seed
in standard padded base64). Use unique seeds and IDs. IDs must start with
a lowercase ASCII letter and contain 1–128 ASCII letters, digits or `-_.:`.
`active-kids` and `current-kid` are reserved. The whole document must fit
in 4096 bytes, including retired entries. Leave one byte free per active
non-current key because changing `true` to `false` increases the size.
The CLI reserves this space when rotating. Axum also
applies the startup provider’s per-secret and aggregate read limits.

If a seed is unavailable or an ID is incompatible, stay on legacy storage
until you can safely retire that key. Test the prepared secret in isolation,
compare all public keys with the original discovery document and verify
the saved signature before cutover. Publish and reload as above.

## Why Rotate Keys?

### Security Reasons

1. **Limit key exposure** - Reduce impact if a key is compromised
2. **Cryptographic hygiene** - Follow security best practices
3. **Compliance requirements** - Meet regulatory rotation schedules
4. **Incident response** - Quickly invalidate potentially compromised keys

### Recommended Schedule

- **Regular rotation**: Every 90 days minimum
- **Incident-based**: Immediately if compromise suspected
- **Before major releases**: Ensure fresh keys for new deployments

## Edge Cookie HMAC Passphrase

The Edge Cookie `ec.passphrase` is long-lived HMAC-SHA256 keying material used to derive visitor EC IDs. Use a high-entropy random value of at least 32 characters; shorter values are rejected at settings validation. Rotating this passphrase changes derived EC IDs and requires rebuilding or allowing expiry of the existing EC identity graph.

## Prerequisites

The rest of this guide covers Fastly. Leave `keyring` disabled and configure
the stores and API credentials below. Serialize management operations, wait
for store propagation between changes and pause signing until all readers
and verifier caches have the new public keys.

### Required Stores

Key rotation requires three Fastly stores:

1. **Config Store** (`jwks_store`) - Stores public JWKs and metadata
   - `current-kid` - The active key identifier
   - `active-kids` - Comma-separated list of valid key IDs
   - Individual JWKs keyed by their `kid`

2. **Secret Store** (`signing_keys`) - Stores private signing keys
   - Each key stored with its `kid` as the key name
   - Values are base64-encoded Ed25519 private keys

3. **Secret Store** (`api-keys`) - Stores Fastly API credentials
   - `api_key` - Fastly API token for managing stores

### Creating Stores

#### 1. Create Config Store

```bash
# Create the config store
fastly config-store create --name=jwks_store

# Get the store ID (you'll need this for configuration)
fastly config-store list
```

Note the Config Store ID from the output.

#### 2. Create Secret Stores

```bash
# Create secret store for signing keys
fastly secret-store create --name=signing_keys

# Create secret store for API credentials
fastly secret-store create --name=api-keys

# Get the store IDs
fastly secret-store list
```

Note both Secret Store IDs from the output.

::: tip Dashboard Alternative
You can also create stores via the Fastly dashboard, but CLI commands are recommended for automation and reproducibility.
:::

### Creating Fastly API Key

Key rotation uses the Fastly API to manage store contents. You need to create an API token:

#### Step 1: Generate API Token

1. Log in to the [Fastly Dashboard](https://manage.fastly.com)
2. Navigate to **Account → API Tokens → Personal Tokens**
3. Click **Create Token**
4. Configure the token:
   - **Name**: `trusted-server-key-rotation`
   - **Scope**: `global:read`, `global:write` (or scope to your specific service)
   - **Expiration**: Set according to your security policy

#### Step 2: Store API Token

Store the API token in the `api-keys` secret store:

```bash
# Read without echoing, then send the API key over stdin rather than argv.
read -rsp 'Fastly API token: ' FASTLY_ROTATION_API_TOKEN && printf '\n'
printf '%s' "$FASTLY_ROTATION_API_TOKEN" | fastly secret-store-entry create \
  --store-id=<your-api-keys-store-id> \
  --name=api_key \
  --stdin
unset FASTLY_ROTATION_API_TOKEN
```

::: warning Keep Your API Token Secure

- Never commit API tokens to version control
- Store them only in Fastly Secret Store
- Rotate API tokens according to your security policy
- Use minimal required permissions
  :::

### Linking Stores to Service

Stores must be linked to your Compute service to be accessible at runtime.

#### Production (CLI)

```bash
# Link config store
fastly service-version compute config-store create \
  --version=<version> \
  --config-store-id=<jwks-store-id> \
  --name=jwks_store

# Link signing keys secret store
fastly service-version compute secret-store create \
  --version=<version> \
  --secret-store-id=<signing-keys-store-id> \
  --name=signing_keys

# Link API keys secret store
fastly service-version compute secret-store create \
  --version=<version> \
  --secret-store-id=<api-keys-store-id> \
  --name=api-keys
```

::: tip Dashboard Linking
You can also link stores via the Fastly dashboard under your service's **Resources** section.
:::

#### Local Development

For local testing, configure stores in `fastly.toml`:

```toml
[local_server.config_stores]
  [local_server.config_stores.jwks_store]
    format = "inline-toml"
    [local_server.config_stores.jwks_store.contents]
      ts-2025-01-01 = "{\"kty\":\"OKP\",\"crv\":\"Ed25519\",\"kid\":\"ts-2025-01-01\",\"use\":\"sig\",\"x\":\"...\"}"
      current-kid = "ts-2025-01-01"
      active-kids = "ts-2025-01-01"

[local_server.secret_stores]
  [[local_server.secret_stores.signing_keys]]
    key = "ts-2025-01-01"
    data = "<signing-key>"

  [[local_server.secret_stores.api-keys]]
    key = "api_key"
    env = "FASTLY_KEY"  # Load from environment variable
```

### Configuration in trusted-server.toml

Update `trusted-server.toml` with your store IDs:

```toml
[request_signing]
enabled = true
config_store_id = "<config-store-id>"  # Your jwks_store ID
secret_store_id = "<secret-store-id>"  # Your signing_keys ID
```

::: tip Getting Store IDs
Use `fastly config-store list` and `fastly secret-store list` to retrieve your store IDs.
:::

### Verification

Verify your setup is correct:

```bash
# Test local development
fastly compute serve -C crates/trusted-server-adapter-fastly

# Check that stores are accessible
curl http://localhost:7676/.well-known/trusted-server.json
```

You should see a JWKS response with your public keys.

## Key Rotation Process

### Architecture

```
┌──────────────────────────────────────┐
│  Key Rotation Flow                   │
├──────────────────────────────────────┤
│                                      │
│  1. Generate new Ed25519 keypair     │
│     ↓                                │
│  2. Store private key (Secret Store) │
│     ↓                                │
│  3. Store public JWK (Config Store)  │
│     ↓                                │
│  4. Update active-kids list          │
│     ↓                                │
│  5. Update current-kid pointer       │
│     ↓                                │
│  6. Both keys now active             │
│                                      │
└──────────────────────────────────────┘
```

### State During Rotation

**Before Rotation**:

- Current key: `ts-2024-01-15`
- Active keys: `["ts-2024-01-15"]`

**After Rotation**:

- Current key: `ts-2024-02-15` (new)
- Active keys: `["ts-2024-01-15", "ts-2024-02-15"]`

**After Grace Period**:

- Current key: `ts-2024-02-15`
- Active keys: `["ts-2024-02-15"]`

## Rotating Keys

### Using the `ts` CLI (Recommended)

`ts keys rotate` calls the rotation endpoint for you. It reads the admin
password from `TRUSTED_SERVER_ADMIN_PASSWORD`, never from a flag, so the
password stays out of shell history and `ps` output. `--service` must be an
HTTPS base URL (plain HTTP is accepted only for loopback development), and
`--username` defaults to `admin`.

```bash
# Read the password without echoing it
read -rs TRUSTED_SERVER_ADMIN_PASSWORD && export TRUSTED_SERVER_ADMIN_PASSWORD

# Let Trusted Server generate a date-based key ID
ts keys rotate --service https://edge.example.com

# Or supply a custom key ID
ts keys rotate --service https://edge.example.com --kid production-2024-q1
```

The command prints the new kid, the previous kid and the active kids. A
refused rotation (for example an invalid kid) exits non-zero and prints the
server's `error` field.

### Using the Rotation Endpoint with curl

Use curl only when the `ts` CLI is unavailable. Add your admin Basic-auth
credentials to each request; prefer a `--netrc-file` over `-u user:password`
so the password does not land in shell history.

**Endpoint**: `POST /_ts/admin/keys/rotate`

#### Automatic Key ID (Recommended)

Let Trusted Server generate a date-based key ID:

```bash
curl -X POST https://your-domain/_ts/admin/keys/rotate \
  -H "Content-Type: application/json" \
  -d '{}'
```

**Response**:

```json
{
  "success": true,
  "message": "Key rotated successfully",
  "new_kid": "ts-2024-02-15",
  "previous_kid": "ts-2024-01-15",
  "active_kids": ["ts-2024-01-15", "ts-2024-02-15"],
  "jwk": {
    "kty": "OKP",
    "crv": "Ed25519",
    "x": "new-public-key-base64url",
    "kid": "ts-2024-02-15",
    "alg": "EdDSA"
  }
}
```

#### Custom Key ID

Specify a custom key identifier:

```bash
curl -X POST https://your-domain/_ts/admin/keys/rotate \
  -H "Content-Type: application/json" \
  -d '{"kid": "production-2024-q1"}'
```

**Response**:

```json
{
  "success": true,
  "message": "Key rotated successfully",
  "new_kid": "production-2024-q1",
  "previous_kid": "ts-2024-01-15",
  "active_kids": ["ts-2024-01-15", "production-2024-q1"],
  "jwk": { ... }
}
```

### Using the Rust API

```rust
use trusted_server_core::request_signing::KeyRotationManager;

// `services` is the request's `&RuntimeServices`. The two arguments are the
// management API IDs of the JWKS config store and the signing secret store.
let manager = KeyRotationManager::new("example-config-store-id", "example-secret-store-id");

// Rotate with automatic kid
let result = manager.rotate_key(services, None).await?;

println!("New key: {}", result.new_kid);
println!("Previous key: {:?}", result.previous_kid);
println!("Active keys: {:?}", result.active_kids);

// Or rotate with custom kid
let custom_result = manager
    .rotate_key(services, Some("my-custom-key".to_string()))
    .await?;
```

## Managing Active Keys

### Listing Active Keys

**Rust API**:

```rust
let manager = KeyRotationManager::new("example-config-store-id", "example-secret-store-id");
let active_keys = manager.list_active_keys(services)?;

for kid in active_keys {
    println!("Active key: {}", kid);
}
```

**Config Store**:
Keys are stored as comma-separated values in the `active-kids` config item:

```
ts-2024-01-15,ts-2024-02-15,ts-2024-03-15
```

### Multiple Active Keys

You can have multiple active keys for:

- **Gradual rollout**: Different services adopt new key at different times
- **Geographic distribution**: Different regions rotate independently
- **A/B testing**: Test new keys with subset of traffic

## Deactivating Keys

### When to Deactivate

Deactivate old keys after:

1. All services have adopted the new key
2. Grace period has elapsed (recommended: 7-30 days)
3. No more requests using the old key
4. Old signatures no longer need verification

### Using the `ts` CLI (Recommended)

```bash
# Remove from active rotation but keep in storage
ts keys deactivate --service https://edge.example.com --kid ts-2024-01-15

# Delete permanently; asks for confirmation first
ts keys deactivate --service https://edge.example.com --kid ts-2024-01-15 --delete
```

`--delete` removes the key from storage for good, so the command asks before
sending. A run whose stdin or stderr is not a terminal (CI, cron, or stderr
redirected to a log) must pass `--yes` alongside `--delete`, or the command
refuses. The command prints the deactivated kid,
whether it was deleted and the active IDs accepted by the management API.
Confirm edge propagation separately through discovery. The server's refusals —
an invalid kid, deactivating the current kid, unreadable or inconsistent signing
metadata — exit non-zero with the server's `error` message.

### Deactivation Endpoint with curl

**Endpoint**: `POST /_ts/admin/keys/deactivate`

#### Deactivate (Keep in Storage)

Remove from active rotation but keep in storage:

```bash
curl -X POST https://your-domain/_ts/admin/keys/deactivate \
  -H "Content-Type: application/json" \
  -d '{
    "kid": "ts-2024-01-15",
    "delete": false
  }'
```

**Response**:

```json
{
  "success": true,
  "message": "Key deactivated successfully",
  "deactivated_kid": "ts-2024-01-15",
  "deleted": false,
  "remaining_active_kids": ["ts-2024-02-15"]
}
```

#### Delete Permanently

Remove from storage completely:

```bash
curl -X POST https://your-domain/_ts/admin/keys/deactivate \
  -H "Content-Type: application/json" \
  -d '{
    "kid": "ts-2024-01-15",
    "delete": true
  }'
```

**Response**:

```json
{
  "success": true,
  "message": "Key deleted successfully",
  "deactivated_kid": "ts-2024-01-15",
  "deleted": true,
  "remaining_active_kids": ["ts-2024-02-15"]
}
```

### Using the Rust API

```rust
let manager = KeyRotationManager::new("example-config-store-id", "example-secret-store-id");

// Deactivate (keep in storage)
manager.deactivate_key(services, "ts-2024-01-15").await?;

// Delete completely
manager.delete_key(services, "ts-2024-01-15").await?;
```

### Safety Checks

The system prevents:

- **Retiring the current key** - Rotate first, so one key always remains active
- **Invalid key IDs** - Rejects malformed and reserved IDs
- **Writes on uncertain state** - Refuses when `current-kid` or `active-kids` is
  unreadable, or when they disagree. See [interrupted writes](#interrupted-fastly-writes)

## Key Naming Conventions

### Date-Based Keys (Default)

Format: `ts-YYYY-MM-DD`

Examples:

- `ts-2024-01-15`
- `ts-2024-02-15`
- `ts-2024-12-31`

**Advantages**:

- Easy to identify key age
- Automatic chronological sorting
- Clear rotation history

### Custom Key IDs

Use descriptive names for specific purposes:

- `production-2024-q1` - Quarterly rotation
- `staging-dev` - Development environment
- `emergency-2024-01` - Emergency rotation
- `service-a-v1` - Service-specific keys

**Advantages**:

- Meaningful identifiers
- Environment separation
- Service isolation

## Rotation Strategies

### Strategy 1: Scheduled Rotation

Schedule rotation independently from retirement. Record the previous
current ID before rotating. After propagation, check both keys in discovery
and confirm that all signers use the new ID. Retire the recorded ID only
after outstanding signatures expire.

### Strategy 2: On-Demand Rotation

Manual rotation when needed:

1. Generate new key
2. Monitor adoption in logs
3. Deactivate when safe
4. Delete after retention period

### Strategy 3: Blue-Green Rotation

Immediate switchover with rollback capability:

1. **Rotate** to new key (both active)
2. **Monitor** for issues
3. **Rollback** if needed (keep old as current)
4. **Commit** if successful (deactivate old)

## Monitoring Key Usage

The examples use the current request’s `services: &RuntimeServices`.

### Track Current Key

```rust
use trusted_server_core::request_signing::get_current_key_id;

let current_kid = get_current_key_id(services)?;
println!("Current signing key: {}", current_kid);
```

### Audit Key Usage

Log which keys are used for signing:

```rust
let signer = RequestSigner::from_services(services)?;
log::info!("Signing request with key: {}", signer.kid);
```

Log which keys are used for verification:

```rust
log::info!("Verifying signature with key: {}", kid);
let verified = verify_signature(payload, signature, kid, services)?;
```

### Metrics to Track

- **Keys per environment**: Active key count
- **Signature failures**: Failed verification attempts
- **Key age**: Time since last rotation
- **Verification latency**: Performance impact

## Best Practices

### 1. Grace Period

Always maintain a grace period:

- **Minimum**: 7 days
- **Recommended**: 30 days
- **Conservative**: 90 days

This allows:

- Partner systems to update cached keys
- In-flight requests to complete
- Troubleshooting signature issues

### 2. Communication

Before rotation, notify partners:

- Send advance notice (7-14 days)
- Publish new key in JWKS endpoint
- Document rotation schedule

### 3. Rollback Plan

Always have a rollback strategy:

- Keep previous key active initially
- Test new key before deactivating old key
- Document reactivation procedure

### 4. Documentation

Document your rotation:

- Record rotation dates
- Track key identifiers
- Note any issues or rollbacks
- Update runbooks

### 5. Testing

Test rotation in staging first:

- Verify new key generation
- Test signature verification
- Validate JWKS endpoint
- Check partner integrations

## Troubleshooting

### Interrupted Fastly writes

Stop all writers and wait for propagation before inspecting both stores.
Only a confirmed absence of both metadata entries permits initialization.
A read failure, partial metadata or a current ID outside the active list
requires investigation before any further change.

The error for an uncertain `active-kids` or `current-kid` write includes
the attempted key ID, even for automatic rotation. Use it to locate the
pair in both stores. Its presence in the error does not confirm activation.

- If writing `active-kids` failed, the write may have taken effect. Keep
  the new pair until you confirm the outcome. If listed, verify discovery
  and the matching private entry before completing activation. Otherwise
  remove only entries confirmed to be unreferenced.
- If the first `current-kid` write failed, confirm the pointer is absent,
  the active list contains exactly the intended single ID, and both the
  public JWK and private entry belong to that operation. Under exclusive
  control, restore only `current-kid` to that ID via Fastly management.
  Wait for propagation and verify a signed request against discovery.
  If any evidence is ambiguous, stop for manual reconciliation. Do not
  regenerate the key.

### Rotation Failed

**Error**: the rotate endpoint answers 500 with `"message": "Key rotation failed"`
and `"error": "Configuration error: failed to store private key '<kid>'"`.

Check the outcome of the first store write before retrying. The usual causes are a
missing Fastly API token and a Fastly API call that the API refused.

**Solutions**:

- Verify all required stores are created (see [Prerequisites](#prerequisites))
- Check Fastly API token is stored in `api-keys` secret store as `api_key`
- Verify `config_store_id` and `secret_store_id` in `trusted-server.toml` match your actual store IDs
- Ensure stores are linked to your Compute service
- Confirm API token has `global:read` and `global:write` permissions

### Cannot Deactivate Key

**Error**: `cannot deactivate '<kid>' because it is the current signing key; rotate first`

**Solutions**:

- Rotate to generate a new key first
- Verify multiple keys are active
- Check active-kids list

### Signature Verification Fails After Rotation

**Symptoms**:

- Old signatures fail to verify
- `Key not found` errors

**Solutions**:

- Verify old key is still in active-kids
- Check JWKS endpoint includes old key
- Wait for partner caches to update

### Key Not in JWKS

**Symptoms**:

- New key missing from `.well-known/trusted-server.json`

**Solutions**:

- Check active-kids includes new key
- Verify JWK stored in Config Store
- Check Config Store cache expiration

## Security Considerations

### Key Compromise Response

If a key is compromised:

1. **Immediate**: Rotate to new key

```bash
ts keys rotate --service https://edge.example.com
```

2. **Urgent**: Deactivate compromised key

```bash
ts keys deactivate --service https://edge.example.com --kid compromised-key
```

3. **Investigation**: Review logs for misuse

4. **Communication**: Notify partners of compromise

5. **Cleanup**: Delete compromised key after investigation

```bash
ts keys deactivate --service https://edge.example.com --kid compromised-key --delete
```

### Access Control

Restrict rotation endpoints:

- Require authentication/authorization
- Use admin-only API keys
- Implement rate limiting
- Audit all rotation attempts

## Next Steps

- Complete the [Prerequisites](#prerequisites) setup if you haven't already
- Learn about [Request Signing](/guide/request-signing) for using keys
- Review [Configuration](/guide/configuration) for additional store setup
- Set up [Testing](/guide/testing) for rotation procedures
- Read about [GDPR Compliance](/guide/gdpr-compliance) for consent signal handling
