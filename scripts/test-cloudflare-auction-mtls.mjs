#!/usr/bin/env node
// Exercise the production Cloudflare Worker with local workerd TLS identities.
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import { createHash, X509Certificate } from 'node:crypto'
import { glob, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import https from 'node:https'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'

import { canonicalJson } from './smoke-fixtures.mjs'

const [runtime, wasm, wasmBindgen = 'wasm-bindgen'] = process.argv.slice(2)
assert(
  runtime && wasm,
  'Usage: node scripts/test-cloudflare-auction-mtls.mjs <workerd> <production-worker.wasm> [wasm-bindgen]'
)

// spawn runs workerd from the fixture workspace, so resolve an explicit path
// against the caller's cwd now; a bare name still resolves through PATH.
const workerd =
  path.basename(runtime) === runtime ? runtime : path.resolve(runtime)
const workspace = await mkdtemp(path.join(os.tmpdir(), 'ts-worker-mtls-'))
const interrupted = new AbortController()
let activeWorker

function interrupt(signal) {
  interrupted.abort(
    new Error('Cloudflare auction mTLS harness interrupted by ' + signal)
  )
  activeWorker?.kill('SIGKILL')
}
process.on('SIGINT', interrupt)
process.on('SIGTERM', interrupt)
const impression = 'auction-slot'
const loopback = '127.0.0.1'

function openssl(...args) {
  execFileSync('openssl', args, {
    cwd: workspace,
    stdio: ['ignore', 'ignore', 'pipe'],
    timeout: 15_000,
  })
}

async function generateCertificates() {
  openssl(
    'req',
    '-x509',
    '-newkey',
    'rsa:2048',
    '-nodes',
    '-days',
    '1',
    '-subj',
    '/CN=Auction fixture CA',
    '-keyout',
    'ca.key',
    '-out',
    'ca.pem'
  )
  for (const name of ['origin', 'blue', 'green']) {
    const extensions =
      name === 'origin'
        ? 'subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n'
        : 'extendedKeyUsage=clientAuth\n'
    await writeFile(path.join(workspace, name + '.ext'), extensions)
    openssl(
      'req',
      '-newkey',
      'rsa:2048',
      '-nodes',
      '-subj',
      '/CN=' + name,
      '-keyout',
      name + '.key',
      '-out',
      name + '.csr'
    )
    openssl(
      'x509',
      '-req',
      '-in',
      name + '.csr',
      '-days',
      '1',
      '-CA',
      'ca.pem',
      '-CAkey',
      'ca.key',
      '-CAcreateserial',
      '-extfile',
      name + '.ext',
      '-out',
      name + '.pem'
    )
  }
}

async function listen(server) {
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, loopback, resolve)
  })
  return server.address().port
}

async function close(server) {
  server.closeAllConnections?.()
  await new Promise((resolve) => server.close(resolve))
}

async function bidder(seat, tlsOptions, requireCertificate) {
  const observed = { connections: 0, certificates: [] }
  const sockets = new Set()
  const server = https.createServer(
    {
      ...tlsOptions,
      requestCert: true,
      rejectUnauthorized: requireCertificate,
    },
    (request, response) => {
      observed.certificates.push(
        request.socket.getPeerCertificate()?.fingerprint256 ?? null
      )
      request.resume()
      request.on('end', () => {
        response.writeHead(200, {
          'Content-Type': 'application/json',
          Connection: 'close',
        })
        response.end(
          JSON.stringify({
            seatbid: [
              {
                seat,
                bid: [
                  {
                    id: seat,
                    impid: impression,
                    price: requireCertificate ? 3.5 : 1.25,
                    adm: '<div>fixture</div>',
                    w: 300,
                    h: 250,
                  },
                ],
              },
            ],
          })
        )
      })
    }
  )
  server.on('connection', (socket) => {
    observed.connections++
    sockets.add(socket)
    socket.once('close', () => sockets.delete(socket))
  })
  const port = await listen(server)
  return {
    origin: 'https://' + loopback + ':' + port,
    observed,
    async close() {
      for (const socket of sockets) socket.destroy()
      await close(server)
    },
  }
}

function auctionConfig(protectedOrigin, plainOrigin, slot) {
  const provider = (origin, mtls) => ({
    endpoint: origin + '/openrtb2/auction',
    mtls,
    protocol: 'openrtb-2.6',
    profile: 'standard',
    routing: 'all_eligible',
    timeout_ms: 3000,
  })
  const data = {
    publisher: {
      domain: 'localhost',
      cookie_domain: 'localhost',
      origin_url: plainOrigin,
      proxy_secret: 'integration_proxy_secret',
    },
    ec: { passphrase: 'integration_ec_passphrase' },
    handlers: [
      {
        path: '^/_ts/admin',
        username: 'fixture',
        password: 'integration_admin_password',
      },
    ],
    auction: {
      enabled: true,
      timeout_ms: 4000,
      mtls_slot: slot,
      providers: {
        protected: provider(protectedOrigin, true),
        plain: provider(plainOrigin, false),
      },
    },
  }
  const sha256 = createHash('sha256').update(canonicalJson(data)).digest('hex')
  const envelope = {
    version: 1,
    generated_at: '2026-06-23T00:00:00Z',
    sha256,
    data,
  }
  return JSON.stringify({ trusted_server_config: JSON.stringify(envelope) })
}

function workerConfig(
  port,
  protectedOrigin,
  plainOrigin,
  slot,
  control,
  snippets
) {
  const binding = (name, value) =>
    '(name = ' +
    JSON.stringify(name) +
    ', text = ' +
    JSON.stringify(value) +
    ')'
  const slots = ['blue', 'green']
  const bindings = [
    binding(
      'TRUSTED_SERVER_CONFIG',
      auctionConfig(protectedOrigin, plainOrigin, slot)
    ),
    binding(
      'integration_admin_password',
      'integration-admin-password-32-bytes-ok'
    ),
    binding(
      'integration_proxy_secret',
      'integration-test-proxy-secret-32-bytes-ok'
    ),
    binding(
      'integration_ec_passphrase',
      'integration-test-ec-secret-padded-32'
    ),
  ]
  for (const identity of slots) {
    const suffix = identity.toUpperCase()
    const hosts =
      control === 'denied-host' && identity === slot
        ? plainOrigin
        : protectedOrigin
    bindings.push(
      binding('EDGEZERO_MTLS_HOSTS_AUCTION_PROVIDERS_' + suffix, hosts)
    )
    if (control !== 'missing-binding' || identity !== slot) {
      bindings.push(
        '(name = "EDGEZERO_MTLS_CERT_AUCTION_PROVIDERS_' +
          suffix +
          '", service = "' +
          identity +
          '")'
      )
    }
  }
  const identities = slots.map(
    (name) => `(name = "${name}", network = (
    allow = ["local"],
    tlsOptions = (trustedCertificates = [embed "ca.pem"], keypair = (
      privateKey = embed "${name}.key", certificateChain = embed "${name}.pem"
    ))
  ))`
  )
  return `using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [
    (name = "fixture", worker = (
      compatibilityDate = "2024-09-23",
      compatibilityFlags = ["nodejs_compat", "cache_option_enabled", "enable_weak_ref", "enable_request_signal"],
      modules = [
        (name = "index.js", esModule = embed "index.js"),
        (name = "fixture.js", esModule = embed "fixture.js"),
        (name = "fixture_bg.wasm", wasm = embed "fixture_bg.wasm"),
        ${snippets.map((file) => `(name = ${JSON.stringify(file)}, esModule = embed ${JSON.stringify(file)})`).join(',\n')}
      ],
      bindings = [${bindings.join(',\n')}]
    )),
    (name = "internet", network = (
      allow = ["local"],
      tlsOptions = (trustedCertificates = [embed "ca.pem"])
    )),
    ${identities.join(',\n')}
  ],
  sockets = [(name = "http", address = "${loopback}:${port}", http = (), service = "fixture")]
);
`
}

function consentCookie() {
  const now = BigInt(Math.floor(Date.now() / 100))
  const bytes = Buffer.alloc(29)
  for (const [offset, width, value] of [
    [0, 6, 2n],
    [6, 36, now],
    [42, 36, now],
    [108, 6, 4n],
    [114, 6, 13n],
    [152, 1, 1n],
  ]) {
    for (let bit = 0; bit < width; bit++) {
      if (value & (1n << BigInt(width - bit - 1))) {
        bytes[Math.floor((offset + bit) / 8)] |= 1 << (7 - ((offset + bit) % 8))
      }
    }
  }
  return 'euconsent-v2=' + bytes.toString('base64url')
}

async function runWorker(port, action) {
  interrupted.signal.throwIfAborted()
  const child = spawn(workerd, ['serve', 'worker.capnp'], {
    cwd: workspace,
    stdio: ['ignore', 'ignore', 'pipe'],
  })
  let diagnostics = ''
  let spawnError
  child.stderr.setEncoding('utf8').on('data', (chunk) => {
    diagnostics += chunk
  })
  activeWorker = child
  const stopped = new Promise((resolve) => {
    child.once('error', (error) => {
      spawnError = error
    })
    child.once('close', resolve)
  })
  const url = 'http://' + loopback + ':' + port
  try {
    for (let attempt = 0; attempt < 100; attempt++) {
      interrupted.signal.throwIfAborted()
      if (spawnError) throw spawnError
      assert(child.exitCode === null, 'workerd stopped before startup')
      let response
      try {
        response = await fetch(url + '/ready', {
          signal: AbortSignal.any([
            interrupted.signal,
            AbortSignal.timeout(500),
          ]),
        })
      } catch {
        await delay(100, undefined, { signal: interrupted.signal })
        continue
      }
      const body = await response.text()
      assert.equal(response.status, 200, body)
      return await action(url)
    }
    throw new Error('workerd did not start')
  } catch (error) {
    throw new Error(String(error) + '\nworkerd stderr:\n' + diagnostics, {
      cause: error,
    })
  } finally {
    child.kill('SIGKILL')
    await stopped
    activeWorker = undefined
  }
}

async function auction(url) {
  const response = await fetch(url + '/auction', {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      cookie: consentCookie(),
      'cf-ipcountry': 'US',
    },
    body: JSON.stringify({
      adUnits: [
        {
          code: impression,
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          bids: [{ bidder: 'exampleBidder', params: {} }],
        },
      ],
    }),
    signal: AbortSignal.any([interrupted.signal, AbortSignal.timeout(10_000)]),
  })
  const body = await response.text()
  assert.equal(response.status, 200, body)
  return JSON.parse(body)
}

try {
  await generateCertificates()
  execFileSync(
    wasmBindgen,
    [
      path.resolve(wasm),
      '--target',
      'web',
      '--out-dir',
      workspace,
      '--out-name',
      'fixture',
    ],
    { timeout: 60_000 }
  )
  await writeFile(
    path.join(workspace, 'index.js'),
    'import module from "./fixture_bg.wasm";\nimport {initSync, fetch} from "./fixture.js";\ninitSync({module});\nexport default {fetch};\n'
  )
  const snippets = await Array.fromAsync(
    glob('snippets/**/*.js', { cwd: workspace })
  )
  const pem = (file) => readFile(path.join(workspace, file))
  const tls = {
    key: await pem('origin.key'),
    cert: await pem('origin.pem'),
    ca: await pem('ca.pem'),
  }
  const protectedBidder = await bidder('protected-seat', tls, true)
  const plainBidder = await bidder('plain-seat', tls, false)
  try {
    for (const [slot, control] of [
      ['blue', 'present'],
      ['green', 'present'],
      ['blue', 'missing-binding'],
      ['green', 'denied-host'],
    ]) {
      const target =
        control === 'present'
          ? protectedBidder
          : await bidder('protected-seat', tls, true)
      try {
        const portProbe = net.createServer()
        const port = await listen(portProbe)
        await close(portProbe)
        target.observed.certificates.length = 0
        plainBidder.observed.certificates.length = 0
        await writeFile(
          path.join(workspace, 'worker.capnp'),
          workerConfig(
            port,
            target.origin,
            plainBidder.origin,
            slot,
            control,
            snippets
          )
        )
        await runWorker(port, async (url) => {
          const response = await auction(url)
          const details = response.ext.orchestrator.provider_details
          const winningBid = response.seatbid[0].bid[0]
          const expectedBid =
            control === 'present' ? 'protected-seat' : 'plain-seat'
          assert.equal(
            winningBid.id,
            expectedBid,
            'should return the expected winning bid'
          )
          const plain = details.find(({ name }) => name === 'plain')
          assert.deepEqual(
            [plain.bid_count, plain.bidders],
            [1, ['plain-seat']]
          )
          assert.deepEqual(
            plainBidder.observed.certificates,
            [null],
            'the plain bidder must see no client certificate'
          )
          const protectedDetail = details.find(
            ({ name }) => name === 'protected'
          )
          if (control === 'present') {
            const fingerprint = new X509Certificate(await pem(slot + '.pem'))
              .fingerprint256
            assert.deepEqual(target.observed.certificates, [fingerprint])
            assert.deepEqual(
              [protectedDetail.bid_count, protectedDetail.bidders],
              [1, ['protected-seat']]
            )
          } else {
            assert.deepEqual(
              [protectedDetail.bid_count, protectedDetail.metadata.error_type],
              [0, 'transport']
            )
            assert.equal(
              target.observed.connections,
              0,
              'policy must fail before the first TCP connection'
            )
          }
        })
        console.log(
          'Cloudflare auction mTLS: ' + slot + ' ' + control + ' passed'
        )
      } finally {
        if (target !== protectedBidder) await target.close()
      }
    }
  } finally {
    await Promise.all([protectedBidder.close(), plainBidder.close()])
  }
} finally {
  await rm(workspace, { recursive: true, force: true })
  process.off('SIGINT', interrupt)
  process.off('SIGTERM', interrupt)
}
