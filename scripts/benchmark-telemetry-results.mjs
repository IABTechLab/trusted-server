import assert from 'node:assert/strict'

// Viceroy prefixes each log record with its endpoint. Group by auction, since
// callbacks from different clients can interleave after their responses end.
export function verifyRecords(work, mode, n, log, captures, userAgent) {
  const sinks = { primary: [], archive: [], tinybird: [] }
  for (const match of log.matchAll(/^bench_(primary|archive) :: (.+)$/gm))
    sinks[match[1]].push(match[2])
  const rejected = work.rows > 512 || work.padding > 0
  const send = mode.tinybird && !rejected
  if (work.launch)
    assert(
      log.includes('All eligible planned provider requests failed to launch')
    )
  if (mode.tinybird && rejected) {
    // A baseline may predate the shared queue or be an earlier build of it.
    const [reason, legacy] =
      work.rows > 512
        ? ['auctions_row_limit=1', 'exceeding 512 row limit']
        : ['auctions_body_limit=1', 'exceeds 1048576 byte limit']
    assert.equal(
      log
        .split('\n')
        .filter(
          (line) =>
            line.startsWith('tslog :: ') &&
            (line.includes(reason) ||
              (mode.name === 'base-tinybird' && line.includes(legacy)))
        ).length,
      n,
      reason
    )
  }
  assert.equal(
    captures.length,
    send ? n * (work.launch ? 2 : 1) : 0,
    'unexpected Tinybird request count'
  )
  for (const body of captures) {
    assert.equal(body.at(-1), 10, 'missing NDJSON delimiter')
    assert(body.length <= (work.launch ? 1024 : 1048576))
    const lines = body.toString().slice(0, -1).split('\n')
    assert.equal(lines.length, work.launch ? 1 : work.rows)
    sinks.tinybird.push(...lines)
  }
  const expected = {
    primary: mode.writers >= 1,
    archive: mode.writers >= 2,
    tinybird: send,
  }
  const totals = {}
  let reference
  for (const [sink, lines] of Object.entries(sinks)) {
    assert.equal(
      lines.length,
      expected[sink] ? n * work.rows : 0,
      sink + ' row count'
    )
    totals[sink] = {
      rows: lines.length,
      bytes: lines.reduce((sum, line) => sum + Buffer.byteLength(line), 0),
    }
    if (!lines.length) continue
    const auctions = new Map()
    for (const line of lines) {
      const row = JSON.parse(line)
      assert.equal(row.user_agent, userAgent)
      assert(row.auction_id)
      if (!auctions.has(row.auction_id)) auctions.set(row.auction_id, [])
      const rows = auctions.get(row.auction_id)
      if (rows.length === 0) {
        assert.equal(row.event_kind, 'summary')
        assert.equal(
          row.terminal_status,
          work.launch ? 'execution_failed' : 'completed'
        )
      } else if (rows.length === 1) {
        assert.equal(row.event_kind, 'provider_call')
        assert.equal(row.status, work.launch ? 'launch_error' : 'success')
        assert.equal(row.provider_bid_count, work.rows - 2)
      } else {
        assert.equal(row.event_kind, 'bid')
      }
      if (reference)
        assert.equal(
          line,
          reference.get(row.auction_id)?.[rows.length],
          'record mismatch across sinks'
        )
      rows.push(line)
    }
    assert.equal(auctions.size, n)
    for (const rows of auctions.values()) {
      assert.equal(rows.length, work.rows)
      if (work.padding)
        assert(Buffer.byteLength(rows.join('\n') + '\n') > 1048576)
    }
    reference = auctions
  }
  return {
    ...totals,
    tinybirdRequests: captures.length,
    tinybirdBytes: captures.reduce((sum, body) => sum + body.length, 0),
  }
}

export function distribution(values) {
  const sorted = values.toSorted((a, b) => a - b)
  const percentile = (p) =>
    Number(sorted[Math.ceil((sorted.length * p) / 100) - 1].toFixed(3))
  return { p50: percentile(50), p95: percentile(95), p99: percentile(99) }
}

// The printed duration is rounded to whole ms. Use the timestamped request
// boundaries instead. Times are in ms and include work after response EOF.
export function measure(clients, log) {
  const requests = new Map()
  for (const [, stamp, id, message] of log.matchAll(
    /^(\S+Z)\s+INFO request\{id=(\d+)\}: (.+)$/gm
  )) {
    const time =
      Date.parse(stamp.slice(0, 19) + 'Z') + Number(stamp.slice(19, -1)) * 1000
    if (message.startsWith('handling request '))
      requests.set(id, { start: time })
    if (message.startsWith('request completed in ')) requests.get(id).end = time
    const heap = message.match(
      /^request completed using ([\d.]+) MiB of WebAssembly heap$/
    )
    if (heap) requests.get(id).heapMiB = Number(heap[1])
  }
  const traces = [...requests.values()]
  assert.equal(traces.length, clients.length, 'missing guest trace')
  for (const { start, end, heapMiB } of traces)
    assert(end > start && heapMiB > 0, 'invalid guest trace')
  const duration =
    Math.max(...traces.map((t) => t.end)) -
    Math.min(...traces.map((t) => t.start))
  return {
    ttfb: distribution(clients.map((c) => c.ttfb)),
    eof: distribution(clients.map((c) => c.eof)),
    guest: distribution(traces.map((t) => t.end - t.start)),
    peakHeapMiB: Math.max(...traces.map((t) => t.heapMiB)),
    guestRps: (clients.length * 1000) / duration,
    clients: clients.map(({ ttfb, eof, body }) => ({
      ttfb,
      eof,
      bytes: Buffer.byteLength(body),
    })),
    traces,
  }
}

// Pool individual observations across rounds, never percentiles of percentiles.
export function summary(cells) {
  const table = [
    '| Workload | Mode | TTFB ms | EOF ms | Guest ms | Guest/s | Heap MiB | RSS MiB |',
    '| --- | --- | --- | --- | --- | ---: | ---: | ---: |',
  ]
  const groups = Map.groupBy(cells, (c) => c.workload + '/' + c.mode)
  for (const group of groups.values()) {
    const { workload, mode } = group[0]
    const clients = group.flatMap((c) => c.clients)
    const traces = group.flatMap((c) => c.traces)
    const times = (values) =>
      Object.values(distribution(values))
        .map((v) => v.toFixed(2))
        .join('/')
    const seconds = group.reduce(
      (sum, c) => sum + c.clients.length / c.guestRps,
      0
    )
    const fields = [
      workload,
      mode,
      times(clients.map((c) => c.ttfb)),
      times(clients.map((c) => c.eof)),
      times(traces.map((t) => t.end - t.start)),
      (clients.length / seconds).toFixed(1),
      Math.max(...group.map((c) => c.peakHeapMiB)),
      (Math.max(...group.map((c) => c.memory.peakKiB)) / 1024).toFixed(1),
    ]
    table.push('| ' + fields.join(' | ') + ' |')
  }
  return (
    'Latency: p50/p95/p99. Memory: maximum across measured rounds.\n\n' +
    table.join('\n') +
    '\n'
  )
}
