// Run via benchmark.sh --telemetry: build both releases, then isolate all traffic on loopback.
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { open } from 'node:fs/promises'
import http from 'node:http'
import https from 'node:https'
import os from 'node:os'
import { resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { parseArgs } from 'node:util'
import {
  measure,
  summary,
  verifyRecords,
} from './benchmark-telemetry-results.mjs'

assert.deepEqual(
  Object.keys(os.networkInterfaces()),
  ['lo'],
  'Use benchmark.sh --telemetry to isolate fixture traffic'
)
const [base, head, cli, ...args] = process.argv.slice(2)
const { values } = parseArgs({
  args,
  options: {
    samples: { type: 'string', default: '50' },
    warmup: { type: 'string', default: '5' },
    rounds: { type: 'string', default: '2' },
    concurrency: { type: 'string', default: '1' },
  },
})
for (const [key, value] of Object.entries(values)) {
  assert(
    Number.isSafeInteger(Number(value)) && Number(value) > 0,
    key + ' must be a positive integer'
  )
}
const samples = Number(values.samples)
const concurrency = Number(values.concurrency)
assert(concurrency <= samples, 'concurrency exceeds samples')

// One provider, one slot, one delivered winner. All losing bids still produce rows.
const workloads = [
  { name: 'typical', rows: 5 },
  ...[511, 512, 513].map((rows) => ({ name: String(rows), rows })),
  { name: 'over-byte-limit', rows: 512, padding: 1536 },
  { name: 'launch-failure', rows: 2, launch: true },
]
const modes = [
  { name: 'base-off', revision: base },
  { name: 'off', revision: head },
  { name: 'base-tinybird', revision: base, tinybird: true },
  { name: 'tinybird', revision: head, tinybird: true },
  { name: 'one', revision: head, writers: 1 },
  { name: 'one+tinybird', revision: head, writers: 1, tinybird: true },
  { name: 'two', revision: head, writers: 2 },
  { name: 'two+tinybird', revision: head, writers: 2, tinybird: true },
]
const root = resolve('target/telemetry-bench')
const cache = resolve(root, 'cache')
const viceroy = process.env.VICEROY_BIN
const wasm = (rev) =>
  resolve(root, rev, 'wasm32-wasip1/release/trusted-server-adapter-fastly.wasm')
const digest = (file) =>
  createHash('sha256').update(readFileSync(file)).digest('hex')
const fixture = 'crates/trusted-server-integration-tests/fixtures/configs'
const read = (file) => readFileSync(file, 'utf8')
const publisher = read(fixture + '/trusted-server.integration.toml').split(
  '[integrations.prebid]'
)[0]
const template = read(fixture + '/viceroy-template.toml')
mkdirSync(cache, { recursive: true })
mkdirSync('benchmark-results', { recursive: true })
const report = mkdtempSync('benchmark-results/auction-')
const scratch = mkdtempSync(root + '/run-')
const adapter = scratch + '/crates/trusted-server-adapter-fastly'
const manifest = adapter + '/fastly.toml'
const runtimeEnv = {
  PATH: process.env.PATH,
  SSL_CERT_FILE: scratch + '/cert.pem',
  NO_COLOR: '1',
}
const results = {
  workloads,
  base,
  head,
  options: values,
  node: process.version,
  host: os.cpus()[0].model,
  viceroy: execFileSync(viceroy, ['--version'], { encoding: 'utf8' }).trim(),
  sha256: {
    base: digest(wasm(base)),
    head: digest(wasm(head)),
    viceroy: digest(viceroy),
  },
  cells: [],
}

// Build the actual app-config envelope with the candidate CLI for both binaries.
// No caller .env, real secrets, or changes to the repository's Fastly manifest.
function configure(work, mode) {
  const names = ['primary', 'archive'].slice(0, mode.writers ?? 0)
  // Same synchronous request-construction failure as the /auction regression test.
  const query = work.launch ? '?x=\\' : ''
  let config =
    publisher +
    `
[auction]
enabled = true
timeout_ms = 2000
[auction.providers.bench]
protocol = "openrtb-2.6"
profile = "standard"
routing = "all_eligible"
endpoint = 'http://127.0.0.1:8888/bid${query}'
`
  if (mode.tinybird)
    config += `
[tinybird]
enabled = true
api_host = "localhost"
auction_dataset = "benchmark"
auction_token_secret = "bench_token"
max_body_bytes = ${work.launch ? 1024 : 1048576}
`
  for (const name of names)
    config += `
[events.destinations.${name}.fastly]
endpoint = "bench_${name}"
`
  if (names.length)
    config += `
[telemetry.auction]
destinations = ${JSON.stringify(names)}
`
  writeFileSync(scratch + '/trusted-server.toml', config)
  writeFileSync(
    manifest,
    template +
      `
[[local_server.secret_stores.trusted_server_secrets]]
key = "bench_token"
data = "synthetic-benchmark-token"
[local_server.config_stores.trusted_server_config]
format = "inline-toml"
[local_server.config_stores.trusted_server_config.contents]
`
  )
  execFileSync(
    cli,
    [
      'config',
      'push',
      '--adapter',
      'fastly',
      '--local',
      '--no-env',
      '--yes',
      '--no-diff',
    ],
    { cwd: scratch, env: runtimeEnv, stdio: 'pipe' }
  )
}

const payload = JSON.stringify({
  adUnits: [{ code: 'slot', mediaTypes: { banner: { sizes: [[300, 250]] } } }],
})
const ua = (work) => 'BenchBrowser/1.0' + 'x'.repeat(work.padding ?? 0)
function post(work) {
  return new Promise((accept, reject) => {
    const start = performance.now()
    const req = http.request(
      'http://127.0.0.1:7676/auction',
      {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          'cf-ipcountry': 'US',
          'user-agent': ua(work),
        },
      },
      (res) => {
        const ttfb = performance.now() - start
        let body = ''
        res
          .setEncoding('utf8')
          .on('data', (chunk) => {
            body += chunk
          })
          .on('error', reject)
        res.on('end', () =>
          accept({
            ttfb,
            eof: performance.now() - start,
            status: res.statusCode,
            body,
          })
        )
      }
    )
    req.on('error', reject).end(payload)
  })
}

function rss(pid) {
  const status = read('/proc/' + pid + '/status')
  return {
    rssKiB: Number(status.match(/VmRSS:\s+(\d+)/)[1]),
    peakKiB: Number(status.match(/VmHWM:\s+(\d+)/)[1]),
  }
}

// Redirect to a regular file, not a pipe draining into the load generator.
// Read only after client EOF. Wait for every guest, not just the last response.
async function collect(child, fd, position, count) {
  const buffer = Buffer.alloc(65536)
  const chunks = []
  let tail = '',
    done = 0
  while (done < count) {
    const { bytesRead: size } = await fd.read(
      buffer,
      0,
      buffer.length,
      position
    )
    if (!size) {
      assert(
        child.exitCode === null && !child.signalCode,
        'Viceroy exited: ' + chunks.at(-1)?.slice(-1000)
      )
      await delay(2)
      continue
    }
    position += size
    const chunk = buffer.toString('utf8', 0, size)
    chunks.push(chunk)
    const lines = (tail + chunk).split('\n')
    tail = lines.pop()
    for (const line of lines) {
      if (line.includes('request completed in ')) done++
    }
  }
  return { text: chunks.join(''), position }
}

let bidderBody,
  bidsReceived = 0
const captures = []
async function run(work, mode, round) {
  configure(work, mode)
  bidderBody = JSON.stringify({
    seatbid: [
      {
        seat: 'seat',
        bid: Array.from({ length: work.rows - 2 }, (_, i) => ({
          id: 'b' + i,
          impid: 'slot',
          price: 1 + i / 100,
          adm: '<div>bid</div>',
          w: 300,
          h: 250,
        })),
      },
    ],
  })
  const fd = await open(scratch + '/viceroy.log', 'w+')
  console.log('Starting', round, work.name, mode.name)
  const child = spawn(
    viceroy,
    [
      '-v',
      '-C',
      manifest,
      '--compilation-cache-dir',
      cache,
      '--addr',
      '127.0.0.1:7676',
      wasm(mode.revision),
    ],
    { cwd: scratch, env: runtimeEnv, stdio: ['ignore', fd.fd, fd.fd] }
  )
  const exited = once(child, 'exit')
  try {
    let position = 0
    while (!read(scratch + '/viceroy.log').includes('Listening on')) {
      assert(
        child.exitCode === null && !child.signalCode,
        read(scratch + '/viceroy.log')
      )
      await delay(25)
    }
    const idle = rss(child.pid)
    async function batch(n) {
      bidsReceived = 0
      captures.length = 0
      const clients = []
      let next = 0
      await Promise.all(
        Array.from({ length: concurrency }, async () => {
          while (next++ < n) clients.push(await post(work))
        })
      )
      const output = await collect(child, fd, position, n)
      position = output.position
      const memory = rss(child.pid)
      assert.equal(
        bidsReceived,
        work.launch ? 0 : n,
        'unexpected number of bidder requests'
      )
      for (const { status, body } of clients) {
        assert.equal(status, work.launch ? 502 : 200, body.slice(0, 300))
        if (!work.launch) {
          const response = JSON.parse(body)
          assert.equal(response.ext.orchestrator.total_bids, work.rows - 2)
          assert.equal(response.seatbid[0].bid[0].id, 'b' + (work.rows - 3))
        }
      }
      const deliveries = verifyRecords(
        work,
        mode,
        n,
        output.text,
        captures,
        ua(work)
      )
      return { deliveries, memory, ...measure(clients, output.text) }
    }
    await batch(Number(values.warmup))
    // Linux clear_refs=5 resets only the peak RSS counter, not the resident pages.
    writeFileSync('/proc/' + child.pid + '/clear_refs', '5')
    const input = {
      rows: samples * work.rows,
      requestBytes: Buffer.byteLength(payload) * samples,
      userAgentBytes: Buffer.byteLength(ua(work)),
      bidderBytes: work.launch ? 0 : Buffer.byteLength(bidderBody) * samples,
    }
    const cell = {
      round,
      workload: work.name,
      mode: mode.name,
      input,
      idle,
      warm: rss(child.pid),
      ...(await batch(samples)),
    }
    results.cells.push(cell)
    console.log(
      round,
      work.name,
      mode.name,
      'p50 ms (headers/EOF/guest)',
      cell.ttfb.p50,
      cell.eof.p50,
      cell.guest.p50
    )
    writeFileSync(report + '/results.json', JSON.stringify(results) + '\n')
  } finally {
    child.kill()
    await exited
    await fd.close()
  }
}

async function main() {
  mkdirSync(adapter, { recursive: true })
  writeFileSync(scratch + '/edgezero.toml', read('edgezero.toml'))
  execFileSync(
    'openssl',
    [
      'req',
      '-x509',
      '-newkey',
      'ec',
      '-pkeyopt',
      'ec_paramgen_curve:prime256v1',
      '-nodes',
      '-days',
      '1',
      '-keyout',
      'key.pem',
      '-out',
      'cert.pem',
      '-subj',
      '/CN=localhost',
      '-addext',
      'subjectAltName=DNS:localhost',
      '-addext',
      'basicConstraints=critical,CA:FALSE',
    ],
    { cwd: scratch, stdio: 'pipe' }
  )
  const bidder = http.createServer((req, res) => {
    assert.equal(req.url, '/bid')
    bidsReceived++
    req.resume()
    res.writeHead(200, { 'content-type': 'application/json' }).end(bidderBody)
  })
  const tinybird = https.createServer(
    { cert: read(scratch + '/cert.pem'), key: read(scratch + '/key.pem') },
    async (req, res) => {
      assert.equal(req.url, '/v0/events?name=benchmark')
      assert.equal(req.method, 'POST')
      assert.equal(
        req.headers.authorization,
        'Bearer synthetic-benchmark-token'
      )
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      captures.push(Buffer.concat(chunks))
      res.end('{}')
    }
  )
  try {
    await once(bidder.listen(8888, '127.0.0.1'), 'listening')
    await once(tinybird.listen(443), 'listening')
    for (let round = 1; round <= Number(values.rounds); round++) {
      for (const work of workloads) {
        for (const mode of round % 2 ? modes : modes.toReversed())
          await run(work, mode, round)
      }
    }
  } finally {
    bidder.close()
    tinybird.close()
  }
}

console.log('Benchmark output:', report)
try {
  await main()
  writeFileSync(report + '/summary.md', summary(results.cells))
  console.log('Completed:', report)
} finally {
  rmSync(scratch, { recursive: true, force: true })
}
