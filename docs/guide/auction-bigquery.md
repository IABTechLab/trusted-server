# Send your first auction to BigQuery

Start with a working Trusted Server **Fastly Compute staging service**. By the
end, you'll have a BigQuery table and a query that identifies the rows from
one synthetic auction. This path uses Fastly log streaming, not Tinybird.
You don't need a Tinybird account, a Google private key or a custom exporter.

## Before you start

- Stage a release that supports auction event destinations, with a working
  `POST /auction` route and a **test** provider eligible for the banner below.
  Use the [Fastly deployment guide](/guide/cli#lifecycle-commands) for the
  initial deploy. Keep event delivery off for now.
- Use a staging Config Store isolated from production. Save its original
  configuration **without** `events` or `telemetry` and the staged version
  number. Every reader of the store must understand the new keys. Don't
  overlap this procedure with another deploy, rollback or config push.
- Review [fields and privacy](/guide/telemetry#data-and-privacy) and
  [logging volume](/guide/telemetry#check-fastly-logging-volume). Enabling
  the destination exports **all** eligible staging auctions, not just your
  test. Use synthetic traffic only.
- Use Bash from the repository root with `gcloud`, `bq`, `fastly`, `ts` and
  `curl`. Authenticate to Google Cloud and Fastly. Export `FASTLY_API_TOKEN`
  from your secret manager for `ts`. You need permission to create Google
  resources and grant access, edit and stage the Fastly service, inspect
  endpoints and store links, and publish the staging configuration.

## 1. Create the table

Replace the example project ID and choose the dataset location before
creation. These commands assume a **new** dataset, table and service
account in the same project. Run each block in the same shell and stop
if a command fails. If reusing a table, compare its schema to
`bigquery/auction_events_raw.sql` instead of recreating it.

```bash
PROJECT_ID=example-project
DATASET=ts_auction_staging
LOCATION=US
ACCOUNT_ID=ts-auction-writer
WRITER="${ACCOUNT_ID}@${PROJECT_ID}.iam.gserviceaccount.com"
TABLE="${PROJECT_ID}.${DATASET}.auction_events_raw"

gcloud services enable bigquery.googleapis.com iam.googleapis.com \
  iamcredentials.googleapis.com --project="$PROJECT_ID"

bq --project_id="$PROJECT_ID" --location="$LOCATION" mk --dataset "$PROJECT_ID:$DATASET"

sed "s/example-project.example_dataset.auction_events_raw/$TABLE/" \
  bigquery/auction_events_raw.sql |
  bq --project_id="$PROJECT_ID" --location="$LOCATION" query --use_legacy_sql=false
```

## 2. Allow Fastly to write without a key

Create a dedicated writer and grant BigQuery Data Editor on **this table**,
not the project. The person running the readback query needs separate
permission to run jobs and read the table.

```bash
gcloud iam service-accounts create "$ACCOUNT_ID" --project="$PROJECT_ID" \
  --display-name="Fastly staging auction writer"

bq --project_id="$PROJECT_ID" --location="$LOCATION" query --use_legacy_sql=false \
  "GRANT \`roles/bigquery.dataEditor\` ON TABLE \`$TABLE\` TO 'serviceAccount:$WRITER'"
```

Copy the **New principals** email from
[Fastly's Google IAM impersonation instructions](https://www.fastly.com/documentation/guides/integrations/streaming-logs/configuring-google-iam-service-account-impersonation-for-fastly-logging/).
This is Fastly's identity, **not** the writer you created. Grant it Service
Account Token Creator on the writer only:

```bash
read -r -p 'Fastly logging principal email: ' FASTLY_PRINCIPAL
gcloud iam service-accounts add-iam-policy-binding "$WRITER" \
  --project="$PROJECT_ID" --member="serviceAccount:$FASTLY_PRINCIPAL" \
  --role=roles/iam.serviceAccountTokenCreator
```

## 3. Stage the logging endpoint

Set the service ID to the service hosting the staging version. Clone the
known compatible version, not whichever version happens to be latest.

```bash
read -r -p 'Fastly service ID: ' SERVICE_ID
read -r -p 'Compatible staged version number: ' SOURCE_VERSION
fastly service version clone --service-id "$SERVICE_ID" --version "$SOURCE_VERSION"
```

Enter the **new numeric version** from the clone output. Verify the draft
retains the compatible package and isolated store link. If the endpoint
already exists, verify its destination instead of creating a duplicate.
Compute requires `--placement none`; the application supplies the JSON.

```bash
read -r -p 'New editable version number: ' DRAFT
fastly service logging bigquery create \
  --service-id "$SERVICE_ID" --version "$DRAFT" \
  --name ts_auction_events --placement none \
  --project-id "$PROJECT_ID" --dataset "$DATASET" \
  --table auction_events_raw --account-name "$ACCOUNT_ID"

fastly service version stage --service-id "$SERVICE_ID" --version "$DRAFT"
```

## 4. Enable delivery in Trusted Server

Add these sections to a copy of your **complete staging app config**.
If the sections already exist, edit them in place. The endpoint name must
match Fastly exactly; `warehouse` is the logical name used by Trusted Server.

```toml
[events.destinations.warehouse.fastly]
endpoint = "ts_auction_events"

[telemetry.auction]
destinations = ["warehouse"]
```

Use the release's `ts` CLI directly. Use a publisher-owned `edgezero.toml`
with the same logical stores as the release. Its referenced `fastly.toml`
must omit `service_id` or match `SERVICE_ID`. The `config-push-fastly` action
clears `FASTLY_SERVICE_ID`. **The staging flag alone does not select a
different Config Store.** Enter the physical name linked on the staged draft.

```bash
read -r -p 'Physical staging Config Store name: ' STAGING_STORE
read -r -p 'Path to publisher edgezero.toml: ' PUBLISHER_MANIFEST
read -r -p 'Path to complete staging app config: ' STAGING_CONFIG

FASTLY_SERVICE_ID="$SERVICE_ID" \
  EDGEZERO__STORES__CONFIG__TRUSTED_SERVER_CONFIG__NAME="$STAGING_STORE" \
  ts config push --adapter fastly --staging \
    --manifest "$PUBLISHER_MANIFEST" --app-config "$STAGING_CONFIG"
```

Wait for store propagation and use a fresh sandbox. Warm reusable sandboxes
retain the settings they started with.

## 5. Send one test auction

Get the [Fastly staging IPv4 address](https://www.fastly.com/documentation/guides/getting-started/services/working-with-staging/)
for your service. Use the configured domain without a scheme or path.
The connection override keeps the correct hostname and TLS certificate
while routing to staging. Use a unique synthetic User-Agent to find the
request without relying on an auction response ID.

```bash
read -r -p 'Service hostname: ' HOST
read -r -p 'Fastly staging IPv4: ' STAGING_IP
PROBE="AuctionSetup/$(date -u +%Y%m%dT%H%M%SZ)-$RANDOM"
echo "Look for: $PROBE"

curl --fail-with-body --show-error --connect-to "::${STAGING_IP:?}:443" \
  -A "$PROBE" -H 'Content-Type: application/json' \
  -d '{"adUnits":[{"code":"banner","mediaTypes":{"banner":{"sizes":[[300,250]]}}}]}' \
  "https://${HOST:?}/auction"
```

Use your test provider's eligible slot code and size if different. A successful
HTTP response is not proof of ingestion: delivery runs after commitment.

## 6. Find the rows in BigQuery

Run this in the same shell. If delivery is still in progress, repeat the
query without sending another auction. The time filter uses UTC and limits
the partitions scanned.

```bash
bq --project_id="$PROJECT_ID" --location="$LOCATION" query --use_legacy_sql=false \
  --parameter="probe:STRING:$PROBE" \
  "SELECT auction_id, event_kind, terminal_status, provider, status,
          provider_bid_count, slot_id, is_win
   FROM \`$TABLE\`
   WHERE event_ts >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 1 HOUR)
     AND auction_source = 'auction_api' AND user_agent = @probe
   ORDER BY auction_id, CASE event_kind WHEN 'summary' THEN 0
     WHEN 'provider_call' THEN 1 ELSE 2 END, provider, slot_id"
```

For one successful bidder returning three bids, expect **five rows** sharing
one telemetry `auction_id`: one `summary` with `terminal_status = completed`,
one `provider_call` and three `bid` rows. A no-bid result has no bid rows.
Use the summary and provider status to distinguish that from missing delivery.

## Troubleshooting

| Symptom                              | What to check                                                                                                                                                                      |
| ------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Config push rejects the endpoint     | Check the exact name on the **staged** numeric version, the physical store link, other live readers and token read permissions. A draft alone is insufficient.                     |
| Google denies access                 | Check that Fastly can impersonate the writer, the writer can edit the table, and `--account-name` contains only the part before `@`. Allow time for IAM changes to propagate.      |
| HTTP succeeds but the query is empty | Confirm the staging IP, fresh sandbox, selected destination, project, dataset, schema and exact probe value. Check Fastly logging errors. Never infer ingestion from HTTP success. |
| Summary but no bids                  | Inspect the terminal and provider statuses, slot eligibility and test bidder response before changing IAM.                                                                         |
| Rows continue after disabling        | Wait for propagation and old sandboxes to drain before retiring the endpoint.                                                                                                      |

To stop the test, set `destinations = []` and repeat the config push. To roll
back to an older reader, restore the saved config **without either new
section** first. Before production, complete the
[staging and rollback checks](/guide/telemetry#qualify-bigquery-delivery-on-staging).
