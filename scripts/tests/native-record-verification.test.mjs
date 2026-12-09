import assert from 'node:assert/strict'
import test from 'node:test'
import {
  assertAfterResponseCompletion,
  containsIdentityUid,
  observationTimeout,
  verifyAfterExit,
} from '../native-record-verification.mjs'

const prefix = '2026-01-01T00:00:00.000Z INFO  '
const draining = `${prefix}[edgezero::native] event=lifecycle phase=draining reason=drain_requested grace_ms=3000`
const written = `${prefix}[trusted_server_core::ec::after_response] After-response lookups: write outcome=written conflicts=0`
const stopped = `${prefix}[edgezero::native] event=lifecycle phase=stopped reason=stopped grace_ms=3000`
const complete = [draining, written, stopped].join('\n')

function fixture({ text = complete, afterResponse = true, state } = {}) {
  const row = {
    pk: { S: 'fixture-partition' },
    sk: { S: 'r#fixture-identity' },
    generation: { N: '2' },
    format: { S: 'edgezero-dynamodb-records-v1' },
    v: { B: Buffer.from(JSON.stringify({ v: 1, ids: {} })).toString('base64') },
  }
  const held = { item: structuredClone(row), afterResponse }
  const put = { key: row.sk.S, item: structuredClone(row), sequence: 10 }
  const events = []
  const reads = []
  const io = {
    state: async () => state ?? { Running: false, ExitCode: 0 },
    nativeKey: (item) => ({ pk: item.pk, sk: item.sk }),
    getNative: async (key) => {
      reads.push(key)
      assert.deepEqual(key, { pk: row.pk, sk: row.sk })
      return structuredClone(row)
    },
    logs: async () => text,
    event: (name, value) => events.push({ name, ...value }),
  }
  return {
    app: { label: 'arbitrary-display-label' },
    held,
    put,
    io,
    row,
    reads,
    events,
  }
}

test('actual verifier retains held, verified and post-exit native rows plus app completion', async () => {
  const f = fixture()
  assert.deepEqual(await verifyAfterExit(f.app, f.held, f.put, f.io), f.row)
  assert.equal(f.reads.length, 1)
  assert.equal(
    f.events[0].name,
    'after-response-application-completion-observed'
  )
  assert.equal(f.events[0].written.line, written)
  assert.equal(f.events.at(-1).name, 'record-verified-after-exit')
  f.row.generation.N = '3'
  assert.equal(
    f.events.at(-1).item.generation.N,
    '2',
    'retained proof is cloned'
  )
})

for (const [name, lines] of [
  ['missing application ACK', [draining, stopped]],
  ['prior seed ACK', [written, draining, stopped]],
  ['ACK after stopped', [draining, stopped, written]],
  [
    'wrong target',
    [draining, written.replace('ec::after_response', 'ec::fixture'), stopped],
  ],
  ['wrong level', [draining, written.replace('INFO', 'DEBUG'), stopped]],
  [
    'failed write',
    [draining, written.replace('outcome=written', 'outcome=failed'), stopped],
  ],
  [
    'no-op write',
    [draining, written.replace('outcome=written', 'outcome=no_row'), stopped],
  ],
]) {
  test(`actual verifier rejects durable matching row + normal exit with ${name}`, async () => {
    const f = fixture({ text: lines.join('\n') })
    // A late DB commit and normal exit satisfy the old verifier, but cannot
    // substitute for application receipt of the selected write's completion.
    await assert.rejects(
      verifyAfterExit(f.app, f.held, f.put, f.io),
      /INFO written completion/
    )
    assert.equal(f.events.length, 0)
  })
}

test('request-time caller does not acquire an after-response ACK obligation', async () => {
  const f = fixture({ afterResponse: false })
  f.io.logs = () =>
    assert.fail('request-time verifier must not read after-response logs')
  assert.deepEqual(await verifyAfterExit(f.app, f.held, f.put, f.io), f.row)
})

test('changed held payload fails even when proxy and final row agree', async () => {
  const f = fixture()
  f.held.item.generation.N = '1'
  await assert.rejects(
    verifyAfterExit(f.app, f.held, f.put, f.io),
    /selected held native payload/
  )
  assert.equal(f.reads.length, 0)
})

test('changed final generation fails even when held and proxy agree', async () => {
  const f = fixture()
  f.io.getNative = async () => ({ ...f.row, generation: { N: '3' } })
  await assert.rejects(
    verifyAfterExit(f.app, f.held, f.put, f.io),
    /post-exit record/
  )
})

test('post-exit verifier never reads a row from a running or failed process', async () => {
  for (const state of [
    { Running: true, ExitCode: null },
    { Running: false, ExitCode: 1 },
  ]) {
    const f = fixture({ state })
    await assert.rejects(verifyAfterExit(f.app, f.held, f.put, f.io))
    assert.equal(f.reads.length, 0)
  }
})

test('lifecycle records require the real INFO target and exact event tokens', () => {
  for (const bad of [
    complete.replace('[edgezero::native]', '[fixture]'),
    complete.replace('phase=draining', 'phase=draining_extra'),
    complete.replace('event=lifecycle', 'event=not_lifecycle'),
    complete.replace(draining, draining.replace('INFO', 'DEBUG')),
  ])
    assert.throws(() => assertAfterResponseCompletion(bad), /INFO draining/)
})

test('UID predicate selects only the configured source and distinctive UID', () => {
  const source = 'sharedid.example.com'
  assert.equal(
    containsIdentityUid(
      { ids: { [source]: { uid: 'fixture-uid' } } },
      source,
      'fixture-uid'
    ),
    true
  )
  for (const value of [
    {},
    { ids: {} },
    { ids: { [source]: { uid: 'other-uid' } } },
    { ids: { 'other.example.com': { uid: 'fixture-uid' } } },
  ]) {
    assert.equal(containsIdentityUid(value, source, 'fixture-uid'), false)
  }
})

test('Docker operation and log caps stay distinct, with one monotonic deadline', () => {
  assert.equal(observationTimeout(undefined, 20000, 'operation', 1000), 20000)
  assert.equal(observationTimeout(undefined, 5000, 'logs', 1000), 5000)
  assert.equal(observationTimeout(1250, 20000, 'operation', 1000), 250)
  assert.equal(observationTimeout(50000, 20000, 'operation', 1000), 20000)
  assert.equal(observationTimeout(50000, 5000, 'logs', 1000), 5000)
  assert.equal(observationTimeout(1000.2, 5000, 'logs', 1000), 1)
  assert.throws(
    () => observationTimeout(1000, 20000, 'operation expired', 1000),
    /operation expired/
  )
  assert.throws(
    () => observationTimeout(999, 5000, 'logs expired', 1000),
    /logs expired/
  )
})
