import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  distribution,
  measure,
  summary as report,
  verifyRecords,
} from '../benchmark-telemetry-results.mjs'

const line = (id, kind, fields) =>
  JSON.stringify({
    auction_id: id,
    user_agent: 'test',
    event_kind: kind,
    ...fields,
  })
const summary = (id) => line(id, 'summary', { terminal_status: 'completed' })
const provider = (id) =>
  line(id, 'provider_call', { status: 'success', provider_bid_count: 1 })
const bid = (id) => line(id, 'bid', { price_cpm: 1 })
const log = (records) =>
  records.map((row) => 'bench_primary :: ' + row + '\n').join('')
const body = (records) => Buffer.from(records.join('\n') + '\n')

test('two interleaved auctions can reach HTTPS in a different order but not with different records', () => {
  const a = [summary(1), provider(1), bid(1)]
  const b = [summary(2), provider(2), bid(2)]
  const platform = log([a[0], ...b, ...a.slice(1)])
  const check = (bodies) =>
    verifyRecords(
      { rows: 3 },
      { writers: 1, tinybird: true },
      2,
      platform,
      bodies,
      'test'
    )
  const result = check([body(b), body(a)])
  assert.equal(result.primary.rows, 6)
  assert.equal(result.tinybirdBytes, result.primary.bytes + 6)
  assert.throws(() => check([body(b)]), /request count/)
  assert.throws(
    () =>
      check([
        body(b),
        body([...a.slice(0, 2), line(1, 'bid', { price_cpm: 2 })]),
      ]),
    /record mismatch/
  )
  assert.throws(() => check([body(b), body(a).subarray(0, -1)]), /delimiter/)
  assert.throws(() => check([body(a), body(a)]))
})

test('a silent sink is not proof that Tinybird rejected an oversized batch', () => {
  const check = (log) =>
    verifyRecords({ rows: 513 }, { tinybird: true }, 1, log, [], 'test')
  assert.throws(() => check(''), /row_limit/)
  assert.throws(() => check('tslog :: auctions_body_limit=1'), /row_limit/)
  assert.equal(check('tslog :: auctions_row_limit=1').tinybird.rows, 0)
  const legacy = 'tslog :: exceeding 512 row limit'
  assert.throws(() => check(legacy), /row_limit/)
  for (const log of [legacy, 'tslog :: auctions_row_limit=1']) {
    const base = { name: 'base-tinybird', tinybird: true }
    assert.equal(
      verifyRecords({ rows: 513 }, base, 1, log, [], 'test').tinybird.rows,
      0
    )
  }
})

test('a 502 must be the marked launch failure with separate summary and detail requests', () => {
  const reason = 'All eligible planned provider requests failed to launch'
  const records = [
    line(1, 'summary', { terminal_status: 'execution_failed' }),
    line(1, 'provider_call', { status: 'launch_error', provider_bid_count: 0 }),
  ]
  const check = (log, bodies) =>
    verifyRecords(
      { launch: true, rows: 2 },
      { tinybird: true },
      1,
      log,
      bodies,
      'test'
    )
  const bodies = records.map((record) => body([record]))
  assert.equal(check(reason, bodies).tinybirdRequests, 2)
  assert.throws(() => check('connection reset', bodies))
  assert.throws(() => check(reason, [body(records)]))
  assert.throws(() => check(reason, bodies.toReversed()))
})

test('trace duration follows request IDs through post-delivery completion, not EOF or rounded text', () => {
  const clients = [
    { ttfb: 1, eof: 2, body: 'ok' },
    { ttfb: 1, eof: 2, body: 'ok' },
  ]
  const trace = (id, stamp, msg) =>
    '2026-01-01T00:00:' +
    stamp +
    'Z  INFO request{id=' +
    id +
    '}: ' +
    msg +
    '\n'
  const start = 'handling request POST /auction'
  const heap = 'request completed using 3.6 MiB of WebAssembly heap'
  const log =
    trace(1, '01.999500', start) +
    trace(2, '02.000000', start) +
    trace(2, '02.003000', heap) +
    trace(2, '02.003250', 'request completed in 3ms') +
    trace(1, '02.008000', heap)
  assert.throws(() => measure(clients, log), /invalid guest trace/)
  const result = measure(
    clients,
    log + trace(1, '02.008000', 'request completed in 9ms')
  )
  assert.equal(result.eof.p95, 2)
  assert.equal(result.guest.p50, 3.25)
  assert.equal(result.guest.p95, 8.5)
  assert.equal(result.peakHeapMiB, 3.6)
  const cell = {
    ...result,
    workload: 'typical',
    mode: 'off',
    memory: { peakKiB: 2048 },
  }
  const slow = {
    ...cell,
    clients: clients.map((c) => ({ ...c, eof: 12 })),
    guestRps: 100,
  }
  const table = report([cell, slow])
  assert.match(
    table,
    /2\.00\/12\.00\/12\.00 \| 3\.25\/8\.50\/8\.50 \| 140\.4 \| 3\.6 \| 2\.0/
  )
  assert.deepEqual(
    distribution(Array.from({ length: 100 }, (_, i) => 100 - i)),
    { p50: 50, p95: 95, p99: 99 }
  )
})
