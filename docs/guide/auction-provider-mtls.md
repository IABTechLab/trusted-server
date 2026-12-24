# Provision auction provider mTLS with OpenSSL

For Cloudflare Workers, see [Wrangler provisioning](#cloudflare-workers).

The Fastly procedure configures Fastly Compute to present a client certificate to a
self-hosted Prebid Server behind an AWS Application Load Balancer (ALB). The
PBS operator owns the CA that the ALB trusts. The Trusted Server operator owns
the client key. The ALB keeps its existing publicly trusted ACM server
certificate and CIDR allowlist.

```mermaid
flowchart TD
    Operator["Trusted Server operator"] -->|CSR only| CA["Offline PBS CA"]
    CA -->|Signed client certificate| Operator
    CA -->|Public CA bundle| S3["S3"] --> ALB["PBS ALB trust store"]
    Operator -->|Client private key| Secret["Fastly Secret Store"]
    Operator -->|Client chain and allowed origins| Config["Fastly Config Store"]
```

You'll need OpenSSL 3, the Fastly CLI, access to the Fastly stores linked to your
service, and access to the PBS AWS deployment. Use approved credentials and
replace the example names. Run the OpenSSL steps in separate private working
folders on encrypted storage, outside any Git checkout. Stop if a command fails.

## 1. Choose or create the client CA

If the PBS operator already has a private CA approved for this use, skip CA
creation and use that operator's issuance process. The example below creates a
dedicated root that signs the client certificate directly. An ALB in verify
mode accepts valid client certificates issued under its trusted CAs. A
dedicated CA avoids trusting unrelated clients that use a shared CA.

On the offline CA machine, create a passphrase-protected key and a CA
certificate. Use a new working folder so you don't overwrite an existing CA.
OpenSSL prompts for the passphrase; don't pass it on the command line.

```bash
umask 077
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 \
  -aes-256-cbc -out ca.key
openssl req -new -x509 -key ca.key -sha256 -days 1825 \
  -config /dev/null -subj '/CN=Example PBS Client CA' \
  -addext 'basicConstraints=critical,CA:TRUE,pathlen:0' \
  -addext 'keyUsage=critical,keyCertSign,cRLSign' \
  -addext 'subjectKeyIdentifier=hash' \
  -out ca.pem
```

Keep `ca.key` and its protected backup offline. Store the passphrase separately
from the key. `ca.pem` is public and can leave the CA machine.

## 2. Issue and check the client certificate

On the Trusted Server operator's machine, create a key and a certificate signing
request (CSR). Use a deployment name as the subject, not a person's name. The
client key is unencrypted PEM because Fastly must load it without a passphrase.
Keep the file readable only by the operator.

```bash
umask 077
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out client.key
openssl req -new -key client.key -sha256 -config /dev/null \
  -subj '/CN=example-publisher-trusted-server-production' -out client.csr
```

Send **only `client.csr`** to the CA operator. On the CA machine, verify the
request signature and check that the requester and subject match the deployment
you intend to authorize. Set the extensions explicitly when you sign. The
one-year lifetime below is an example; use a shorter lifetime if your policy
requires it, and don't issue a leaf that outlives the CA.

```bash
openssl req -in client.csr -noout -verify -subject

cat > client-ext.cnf <<'EOF'
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = clientAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid,issuer
EOF

openssl x509 -req -in client.csr -CA ca.pem -CAkey ca.key \
  -sha256 -days 365 -extfile client-ext.cnf -out client.pem
```

Return `client.pem` and the public CA certificate to the Trusted Server
operator. If your CA uses intermediates, return those too. On the Trusted Server
operator's machine, verify the intended chain, inspect the expiry and record the
serial for the rollout checks. `cmp` must exit successfully before you upload.

```bash
openssl verify -purpose sslclient -CAfile ca.pem client.pem
openssl x509 -in client.pem -noout -subject -issuer -dates -serial -ext extendedKeyUsage
openssl x509 -in client.pem -noout -pubkey > client-cert.pub
openssl pkey -in client.key -pubout > client-key.pub
cmp client-cert.pub client-key.pub
```

Check for `TLS Web Client Authentication` in the extension output. For a leaf
signed directly by the trusted root, use `client.pem` as the whole chain. If
there are intermediates, add `-untrusted intermediates.pem` to `openssl verify`
and append those PEM certificates to `client-chain.pem` in issuer order, with
the leaf first. Don't append the trusted root to the presented chain.

```bash
# For the direct-signing CA above:
cp client.pem client-chain.pem
```

## 3. Stage the material in Fastly and S3

Deploy a Trusted Server version that supports `mtls` and `mtls_slot` before
pushing either field. Older versions reject these fields, even on requests that
don't run an auction. If your deployment workflow pushes config before the
binary, do the binary upgrade and config change in separate runs.

Set the physical store IDs linked to the service as `trusted_server_secrets`
and `trusted_server_config`. The commands below create or replace entries. Use
`blue` for initial setup; for a renewal, set `SLOT` to the **idle** slot. Never
use these commands to replace an active key and chain.

```bash
SECRET_STORE_ID='<id linked as trusted_server_secrets>'
CONFIG_STORE_ID='<id linked as trusted_server_config>'
SLOT=blue
IDENTITY="auction-providers-${SLOT}"

printf '%s\n' 'https://pbs.example.com' > hosts.txt

fastly secret-store-entry create --store-id "$SECRET_STORE_ID" \
  --name "${IDENTITY}.private-key" --file client.key --recreate-allow
fastly config-store-entry update --store-id "$CONFIG_STORE_ID" \
  --key "${IDENTITY}.certificate" --upsert --stdin < client-chain.pem
fastly config-store-entry update --store-id "$CONFIG_STORE_ID" \
  --key "${IDENTITY}.hosts" --upsert --stdin < hosts.txt
```

`hosts.txt` has one HTTPS origin per line, with a port if non-default and no
URL path. Add every provider that uses mTLS. The hosts entry can be at most
4,000 bytes, and the certificate chain at most 8,000 bytes. `ts config push`
does not manage these entries. Keep both private keys out of Git, CI logs,
Terraform variables and state, and S3. The mounted Fastly Secret Store is the
only deployed copy of `client.key`.

For the CA above, the ALB bundle is just `ca.pem`. With another CA, use the PEM
trust bundle the PBS operator approves. It must contain only public CA
certificates, with no blank lines. In the AWS account for PBS, grant the
Terraform principal `s3:GetObject` on the bundle, then upload it to the approved
bucket. Give each revision a new object key; overwriting the same key doesn't
change the Terraform inputs for the trust store.

```bash
PBS_CA_BUCKET='<approved S3 bucket>'
PBS_CA_KEY='client-ca/bundle-v1.pem'
aws s3 cp ca.pem "s3://${PBS_CA_BUCKET}/${PBS_CA_KEY}"
```

## 4. Enable and verify one region at a time

1. After the Fastly entries have propagated, set `mtls = true` on the
   [HTTPS auction provider](auction-orchestration.md#provider-mtls) in your
   existing config and [push it to Fastly](cli.md#configuration-commands). The slot defaults
   to `blue`. Wait for the config to reach the serving sandboxes. With
   `reusable-sandbox`, existing sandboxes don't load the new config until they
   recycle.
2. Follow the [PBS AWS runbook](https://github.com/IABTechLab/trusted-server/blob/main/deploy/pbs-example/RUNBOOK.md#optional-alb-mutual-tls)
   to enable ALB verification. Set both `east_client_ca_bundle_s3_bucket` and
   `east_client_ca_bundle_s3_key` for the east region, or the corresponding
   `west_` pair for the west region. Check that the reviewed Terraform plan
   creates the trust store, changes the listener to `verify`, and leaves the ACM
   certificate and CIDR allowlist unchanged. Set the region's
   `east_connection_logs_bucket` or `west_connection_logs_bucket` as described
   in the runbook if connection logs aren't already enabled.
3. Probe the regional listener from an allowed network, using the hostname
   covered by its ACM certificate. The first command should return a healthy
   `/status`. The second should fail the TLS exchange because it has no client
   certificate. A network timeout or HTTP error doesn't prove rejection. Don't
   bypass server certificate verification.

   ```bash
   PBS_ORIGIN='https://pbs.example.com'
   curl -q --fail --show-error --cert client-chain.pem --key client.key \
     "${PBS_ORIGIN}/status"
   curl -q --verbose --output /dev/null "${PBS_ORIGIN}/status"
   ```

4. Run an auction through Trusted Server that routes to PBS in that region.
   Check that the provider responds successfully. In the ALB connection logs,
   check `tls_verify_status` and match the successful connection's leaf serial
   against the OpenSSL output. The target group's HTTP health check does not
   use mTLS and cannot prove this path works. Once these checks pass, repeat
   the rollout for the next region.
5. Record the issuer, client certificate serial and expiry, and active slot.
   Schedule renewal before expiration and remove the temporary local copy of
   `client.key` after verification. Retain the public certificates and the
   offline CA material.

## 5. Renew or roll back

Generate a fresh key and certificate and check the pair as above. Fill the idle
slot, wait for the entries to propagate, then switch `[auction] mtls_slot` to
that slot. Check auctions and the new leaf serial. Keep the old slot and its
certificate valid during the rollback window so you can switch back without
rewriting Fastly entries. Updating an active slot in place can pair a new key
with an old certificate because the two stores propagate independently.

For a CA change, first switch the ALB trust store to a bundle containing both
CAs under a new S3 object key. Rotate the client slot and verify it, then apply
another bundle containing only the new CA once the rollback window is closed.
The Terraform example does not configure certificate revocation lists, so
issuing a new leaf by itself does not revoke the old one.

To disable mTLS entirely, turn ALB verification off first, then remove the
provider's `mtls` field. Remove `mtls_slot` too before deploying a binary that
does not support it. See [Provider mTLS troubleshooting](auction-orchestration.md#failures)
for missing, mismatched or invalid Fastly entries.

## Cloudflare Workers

Follow [the OpenSSL steps above](#_2-issue-and-check-the-client-certificate) in
a separate directory for each slot, named `blue` and `green` in this example.
Upload each slot's `client-chain.pem` and matching `client.key` with Wrangler.
Use the returned certificate ID in the corresponding Worker environment.
Keep the private keys out of Git and logs, and remove the temporary local key
copies after verifying the uploads.

```bash
wrangler mtls-certificate upload --cert blue/client-chain.pem --key blue/client.key --name auction-providers-blue
wrangler mtls-certificate upload --cert green/client-chain.pem --key green/client.key --name auction-providers-green
```

```toml
[[mtls_certificates]]
binding = "EDGEZERO_MTLS_CERT_AUCTION_PROVIDERS_BLUE"
certificate_id = "<blue certificate ID>"

[[mtls_certificates]]
binding = "EDGEZERO_MTLS_CERT_AUCTION_PROVIDERS_GREEN"
certificate_id = "<green certificate ID>"

[vars]
EDGEZERO_MTLS_HOSTS_AUCTION_PROVIDERS_BLUE = "https://pbs.example.com"
EDGEZERO_MTLS_HOSTS_AUCTION_PROVIDERS_GREEN = "https://pbs.example.com"
```

Declare each `EDGEZERO_MTLS_CERT_*` name only as an `[[mtls_certificates]]`
binding. The Worker presents a certificate only through a Wrangler mTLS
binding and cannot check a binding's type at runtime, so a binding of another
type under that name is not rejected. Verify the binding with a staging or
canary auction as described below.

The example above applies to the default environment. Merge the host variables
into its existing `[vars]` table. For `wrangler deploy --env <name>`, put the
certificates in `[[env.<name>.mtls_certificates]]` and the host variables in
`[env.<name>.vars]`. A multiline value can list one exact HTTPS origin per
line. Each origin must also be
permitted by the `[capabilities.outbound] hosts` list in `edgezero.toml`, which
the Worker bakes in at build time and which allows every host by default. Use an origin that accepts Worker
mTLS traffic. Cloudflare reports HTTP 520 when an mTLS request targets a
Cloudflare-proxied destination.

Deploy the supporting Worker with its bindings before enabling `mtls = true`
on the HTTPS provider. Follow the [Worker configuration handoff](./cloudflare.md#configure-a-deployed-worker)
to publish the validated app config, put the new nested envelope in the
Worker's `TRUSTED_SERVER_CONFIG` variable, and deploy the Worker. A config push
writes the envelope to KV. Each request reads its current Worker bindings, including
`TRUSTED_SERVER_CONFIG`, even when Cloudflare reuses a running instance.

First enable `mtls = true` on a staging Worker or canary provider and send
an auction that routes to that bidder. Confirm its bid in the response and
match the certificate fingerprint observed at the bidder to the active slot.
Then enable mTLS for production traffic and repeat the check. A missing
binding or disallowed origin fails that provider before fetch.

For rotation, upload a replacement for the idle slot and deploy the updated
binding. Switch `[auction] mtls_slot` after the updated Worker is serving,
then repeat the configuration handoff and deploy with the refreshed variable.
Repeat the auction and confirm the bidder observes the new fingerprint. Keep
the prior slot available until the switch is verified.

To roll back a rotation, select the prior slot and deploy with the refreshed
app config in `TRUSTED_SERVER_CONFIG`. To turn off mTLS or downgrade to a Worker
version that rejects `mtls`, first turn off client certificate verification at
the bidder so it can accept requests without a certificate. Then clear the
provider flag. Remove `[auction] mtls_slot` too if the target version predates
that field. Deploy the updated variable with the supporting version before
deploying the older one.
