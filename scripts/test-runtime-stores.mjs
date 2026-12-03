#!/usr/bin/env node
// Exercise the adapters' actual request services in their local worker runtimes.
import assert from 'node:assert/strict'
import { execFile, spawn } from 'node:child_process'
import { createHash, generateKeyPairSync, sign, verify } from 'node:crypto'
import {
  copyFile,
  mkdir,
  mkdtemp,
  open,
  readFile,
  rm,
  writeFile,
} from 'node:fs/promises'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { parseArgs, promisify } from 'node:util'

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    runtime: { type: 'string' },
    'wasm-bindgen': { type: 'string', default: 'wasm-bindgen' },
    'target-dir': { type: 'string' },
    artifact: { type: 'string' },
    'only-bridge': { type: 'boolean', default: false },
  },
})
const [adapter] = positionals
assert(positionals.length === 1 && ['cloudflare', 'spin'].includes(adapter))
assert(values.runtime, 'Supply --runtime with the local runtime executable')
assert(!values['only-bridge'] || adapter === 'spin')
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const artifact = path.resolve(
  values.artifact ??
    path.join(
      values['target-dir'] ?? path.join(root, 'target'),
      adapter === 'spin' ? 'wasm32-wasip1' : 'wasm32-unknown-unknown',
      'debug/examples/store_runtime.wasm'
    )
)
const execute = promisify(execFile)
const interrupted = new AbortController()
const workspace = await mkdtemp(path.join(os.tmpdir(), 'ts-runtime-stores-'))
let child
let childStopped
let originRequests = 0
const bidderRequests = []
let bidderFailure
const { publicKey, privateKey } = generateKeyPairSync('ed25519')
const publicJwk = {
  ...publicKey.export({ format: 'jwk' }),
  kid: 'fixture-kid',
  alg: 'EdDSA',
}
const privateBytes = Buffer.from(
  privateKey.export({ format: 'jwk' }).d,
  'base64url'
).toString('base64')
const origin = http.createServer(async (request, response) => {
  originRequests++
  if (request.url === '/bid') {
    try {
      const chunks = []
      for await (const chunk of request) chunks.push(chunk)
      const bid = JSON.parse(Buffer.concat(chunks).toString())
      bidderRequests.push(bid)
      response.writeHead(200, { 'content-type': 'application/json' })
      response.end(JSON.stringify({ id: bid.id, seatbid: [] }))
    } catch (error) {
      bidderFailure = error
      response.writeHead(400)
      response.end('invalid fixture request')
    }
    return
  }
  response.writeHead(200, { 'content-type': 'text/html' })
  response.end('<!doctype html><p>fixture publisher</p>')
})

async function listen(server) {
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  return server.address().port
}

async function availablePort() {
  const server = net.createServer()
  const port = await listen(server)
  await new Promise((resolve) => server.close(resolve))
  return port
}

function signalRuntime(signal) {
  // Descendants can outlive the launcher; its process group remains owned.
  if (!child?.pid) return
  try {
    process.kill(process.platform === 'win32' ? child.pid : -child.pid, signal)
  } catch (error) {
    if (error.code !== 'ESRCH') throw error
  }
}

async function stopRuntime() {
  if (!child) return
  signalRuntime('SIGTERM')
  await Promise.race([childStopped, delay(3000, undefined, { ref: false })])
  signalRuntime('SIGKILL')
  await childStopped
  child = undefined
}

function interrupt(signal) {
  interrupted.abort(new Error(`Runtime-store harness interrupted by ${signal}`))
  signalRuntime('SIGTERM')
}
process.on('SIGINT', interrupt)
process.on('SIGTERM', interrupt)

function sorted(value) {
  if (Array.isArray(value)) return value.map(sorted)
  if (value && typeof value === 'object') {
    return Object.fromEntries(
      Object.keys(value)
        .sort()
        .map((key) => [key, sorted(value[key])])
    )
  }
  return value
}

function envelope(originPort, port) {
  const data = sorted({
    ec: { passphrase: 'ec_passphrase' },
    handlers: [
      {
        path: '^/_ts/admin',
        username: 'fixture',
        password: 'handler_password',
      },
    ],
    publisher: {
      domain: '127.0.0.1',
      cookie_domain: '127.0.0.1',
      origin_url: `http://127.0.0.1:${originPort}`,
      public_origin: `http://127.0.0.1:${port}`,
      proxy_secret: 'publisher_proxy_secret',
    },
    request_signing: {
      enabled: true,
      config_store_id: 'fixture-signing-config',
      secret_store_id: 'fixture-signing-secrets',
    },
    auction: {
      enabled: true,
      timeout_ms: 1500,
      providers: {
        fixture: {
          protocol: 'openrtb-2.6',
          profile: 'prebid-server',
          endpoint: `http://127.0.0.1:${originPort}/bid`,
          routing: 'explicit',
        },
      },
      bidders: { 'fixture-bidder': { provider: 'fixture' } },
    },
  })
  return JSON.stringify({
    data,
    sha256: createHash('sha256').update(JSON.stringify(data)).digest('hex'),
    version: 1,
    generated_at: '2026-12-01T00:00:00Z',
  })
}

const secrets = {
  handler_password: 'fixture-handler-password-32-bytes-minimum',
  publisher_proxy_secret: 'fixture-publisher-secret-32-bytes-minimum',
  ec_passphrase: 'fixture-cookie-passphrase-32-bytes-minimum',
}

function variableName(store, key) {
  const encode = (value) =>
    [...Buffer.from(value)]
      .map((byte) =>
        (byte >= 97 && byte <= 122) || (byte >= 48 && byte <= 57)
          ? String.fromCharCode(byte)
          : `_x${byte.toString(16).padStart(2, '0')}`
      )
      .join('')
  return `v_${encode(store)}_v_${encode(key)}`
}

// Synthetic current TCF core grant: exercise the real consent gate, rather than
// changing the unknown-geo policy or disabling consent validation for the test.
function consentCookie() {
  const bytes = Buffer.alloc(40)
  const field = (offset, width, value) => {
    for (let index = 0; index < width; index++) {
      const bit = Number((BigInt(value) >> BigInt(width - index - 1)) & 1n)
      bytes[Math.floor((offset + index) / 8)] |=
        bit << (7 - ((offset + index) % 8))
    }
  }
  const now = Math.floor(Date.now() / 100)
  field(0, 6, 2)
  field(6, 36, now)
  field(42, 36, now)
  field(78, 12, 1)
  field(90, 12, 1)
  field(108, 6, 4)
  field(114, 6, 13)
  field(120, 12, 1)
  field(132, 6, 4)
  field(138, 1, 1)
  for (const purpose of [1, 2, 4]) field(151 + purpose, 1, 1)
  field(201, 6, 20)
  field(207, 6, 18)
  return `euconsent-v2=${bytes.toString('base64url')}`
}

async function waitForListener(port) {
  assert(child.pid, 'Runtime executable did not start')
  for (let attempt = 0; attempt < 300; attempt++) {
    interrupted.signal.throwIfAborted()
    assert(
      child.exitCode === null && child.signalCode === null,
      'Runtime exited before listening'
    )
    const connected = await new Promise((resolve) => {
      const socket = net.createConnection({ host: '127.0.0.1', port })
      const done = (result) => {
        socket.destroy()
        resolve(result)
      }
      socket.setTimeout(100)
      socket.once('connect', () => done(true))
      socket.once('error', () => done(false))
      socket.once('timeout', () => done(false))
    })
    if (connected) return
    await delay(100, undefined, { signal: interrupted.signal })
  }
  assert.fail('Runtime did not listen within 30 seconds')
}

async function request(port, route, options = {}, expectedStatus = 200) {
  const response = await fetch(`http://127.0.0.1:${port}${route}`, {
    ...options,
    redirect: 'manual',
    signal: AbortSignal.any([interrupted.signal, AbortSignal.timeout(5000)]),
  })
  const body = await response.text()
  assert.equal(
    response.status,
    expectedStatus,
    `${route} returned ${response.status}: ${body}`
  )
  return body
}

async function runVariant(originPort, hasRuntimeStore, failure = 'none') {
  const work = path.join(
    workspace,
    `${hasRuntimeStore ? 'bound' : 'missing'}-${failure}`
  )
  await mkdir(work, { recursive: true })
  const port = await availablePort()
  const blob = envelope(originPort, port)
  let args
  if (adapter === 'cloudflare') {
    await execute(
      values['wasm-bindgen'],
      [artifact, '--target', 'web', '--out-dir', work, '--out-name', 'fixture'],
      { timeout: 60000 }
    )
    await writeFile(
      path.join(work, 'index.js'),
      'import module from "./fixture_bg.wasm";\nimport {initSync,fetch} from "./fixture.js";\ninitSync({module});\nexport default {fetch};\n'
    )
    await copyFile(
      path.join(root, '.tool-versions'),
      path.join(work, '.tool-versions')
    )
    const vars = {
      TRUSTED_SERVER_CONFIG: JSON.stringify({ trusted_server_config: blob }),
      ...secrets,
      secret: 'fixture-secret',
    }
    const config = path.join(work, 'wrangler.toml')
    await writeFile(
      config,
      `name = "runtime-store-fixture"\nmain = "index.js"\ncompatibility_date = "2024-09-23"\ncompatibility_flags = ["cache_option_enabled", "enable_weak_ref", "enable_request_signal"]\n${hasRuntimeStore ? '[[kv_namespaces]]\nbinding = "TRUSTED_SERVER_RUNTIME_KV"\nid = "00000000000000000000000000000001"\n' : ''}[vars]\n${Object.entries(
        vars
      )
        .map(([key, value]) => `${key} = ${JSON.stringify(value)}`)
        .join('\n')}\n`
    )
    args = [
      'dev',
      '--local',
      '--port',
      String(port),
      '--ip',
      '127.0.0.1',
      '--config',
      config,
    ]
  } else {
    const variables = Object.fromEntries(
      Object.entries(secrets).map(([key, value]) => [
        variableName('trusted_server_secrets', key),
        value,
      ])
    )
    variables[variableName('fixture-secrets', 'secret')] = 'fixture-secret'
    if (failure !== 'missing-private-key')
      variables[variableName('signing_keys', 'fixture-kid')] = privateBytes
    const config = path.join(work, 'spin.toml')
    await writeFile(
      config,
      `spin_manifest_version = 2\n[application]\nname = "runtime-store-fixture"\nversion = "0.1.0"\n[variables]\n${Object.entries(
        variables
      )
        .map(
          ([key, value]) =>
            `${key} = { default = ${JSON.stringify(value)}, secret = true }`
        )
        .join(
          '\n'
        )}\n[[trigger.http]]\nroute = "/..."\ncomponent = "fixture"\n[component.fixture]\nsource = ${JSON.stringify(artifact)}\nallowed_outbound_hosts = ["http://127.0.0.1:*"]\nkey_value_stores = ${JSON.stringify(hasRuntimeStore ? ['default', 'trusted_server_runtime_kv'] : ['default'])}\n[component.fixture.variables]\n${Object.keys(
        variables
      )
        .map((key) => `${key} = "{{ ${key} }}"`)
        .join('\n')}\n`
    )
    const runtime = path.join(work, 'runtime.toml')
    await writeFile(
      runtime,
      '[key_value_store.default]\ntype = "spin"\npath = "default.db"\n[key_value_store.trusted_server_runtime_kv]\ntype = "spin"\npath = "runtime.db"\n'
    )
    args = [
      'up',
      '--from',
      config,
      '--runtime-config-file',
      runtime,
      '--listen',
      `127.0.0.1:${port}`,
      '--key-value',
      `trusted_server_config=${blob}`,
      '--key-value',
      'current-kid=fixture-kid',
    ]
    if (failure !== 'missing-metadata')
      args.push(
        '--key-value',
        'active-kids=fixture-kid',
        '--key-value',
        `fixture-kid=${JSON.stringify(publicJwk)}`
      )
  }
  const log = await open(path.join(work, 'runtime.log'), 'w')
  try {
    const env = {
      PATH: process.env.PATH,
      HOME: process.env.HOME,
      TMPDIR: process.env.TMPDIR,
      RUST_LOG: 'info',
      WRANGLER_SEND_METRICS: 'false',
      WRANGLER_LOG_PATH: path.join(work, 'wrangler-logs'),
    }
    child = spawn(values.runtime, args, {
      cwd: work,
      env,
      stdio: ['ignore', log.fd, log.fd],
      detached: process.platform !== 'win32',
    })
    childStopped = new Promise((resolve) => {
      child.once('exit', resolve)
      child.once('error', resolve)
    })
    await waitForListener(port)
    const probe = (operation) => request(port, `/__runtime-kv/${operation}`)
    if (adapter === 'spin' && hasRuntimeStore && failure === 'none') {
      const started = performance.now()
      assert.equal(await probe('direct-config'), 'fixture-kid')
      assert(
        performance.now() - started >= 80,
        'Direct control must reach the real 100 ms WASI delay'
      )
      assert.equal(
        await probe('delayed-config'),
        'fixture-kid',
        'Actual synchronous bridge must complete the suspended host operation'
      )
      if (values['only-bridge']) return
    }
    const before = originRequests
    const configResult =
      adapter === 'spin' ? 'config:fixture-kid' : 'config-error'
    assert.equal(await probe('config'), configResult)
    assert.equal(await probe('config-missing'), 'config-error')
    assert.equal(await probe('secret'), 'secret-bytes:14')
    assert.equal(await probe('secret-missing'), 'secret-error')
    if (hasRuntimeStore) {
      assert.equal(await probe('get'), 'missing')
      assert.equal(await probe('put'), 'written')
      assert.equal(await request(port, '/ready'), 'ready')
      assert.equal(await probe('get'), 'value:runtime-sentinel')
      assert.equal(
        await probe('config'),
        configResult,
        'Runtime write must not replace config metadata with the same key'
      )
      assert.equal(await probe('delete'), 'deleted')
      assert.equal(await probe('get'), 'missing')
      assert.equal(
        await probe('config'),
        configResult,
        'Runtime delete must not remove config metadata'
      )
    } else {
      const missing =
        adapter === 'spin' ? 'open-failed:InvalidConfiguration' : 'unavailable'
      for (const operation of ['get', 'put', 'delete'])
        assert.equal(await probe(operation), missing)
    }
    assert.equal(await request(port, '/ready'), 'ready')
    assert.equal(
      originRequests,
      before,
      'Store operations and readiness must not reach the publisher'
    )
    assert((await request(port, '/')).includes('fixture publisher'))
    assert(
      originRequests > before,
      'Ordinary production publisher route must reach the real origin'
    )
    const hasPublicMetadata =
      adapter === 'spin' && failure !== 'missing-metadata'
    const discovery = await request(
      port,
      '/.well-known/trusted-server.json',
      {},
      hasPublicMetadata ? 200 : 500
    )
    if (hasPublicMetadata)
      assert.deepEqual(JSON.parse(discovery).jwks.keys, [publicJwk])
    const payload = 'fictional verification payload'
    const verified = JSON.parse(
      await request(port, '/verify-signature', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          payload,
          signature: sign(null, Buffer.from(payload), privateKey).toString(
            'base64url'
          ),
          kid: 'fixture-kid',
        }),
      })
    )
    assert.equal(
      verified.verified,
      hasPublicMetadata,
      'Actual verification endpoint must retain its config-store contract'
    )
    const tampered = JSON.parse(
      await request(port, '/verify-signature', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          payload: `${payload}-tampered`,
          signature: sign(null, Buffer.from(payload), privateKey).toString(
            'base64url'
          ),
          kid: 'fixture-kid',
        }),
      })
    )
    assert.equal(tampered.verified, false, 'A changed payload must not verify')
    const beforeBid = bidderRequests.length
    const canSign = adapter === 'spin' && failure !== 'missing-private-key'
    await request(
      port,
      '/auction',
      {
        method: 'POST',
        headers: {
          'content-type': 'application/json',
          cookie: consentCookie(),
        },
        body: JSON.stringify({
          adUnits: [
            {
              code: 'fixture-slot',
              mediaTypes: { banner: { sizes: [[300, 250]] } },
              bids: [
                {
                  bidder: 'fixture-bidder',
                  params: { placementId: 'fixture-placement' },
                },
              ],
            },
          ],
        }),
      },
      canSign ? 200 : 502
    )
    assert.equal(
      bidderFailure,
      undefined,
      'Actual provider request must parse as OpenRTB'
    )
    assert.equal(
      bidderRequests.length - beforeBid,
      canSign ? 1 : 0,
      'Signing admission must control actual provider dispatch'
    )
    if (canSign) {
      const bid = bidderRequests.at(-1)
      const signature = bid.ext?.trusted_server
      assert.equal(signature?.kid, 'fixture-kid')
      const canonical = JSON.stringify({
        version: signature.version,
        kid: signature.kid,
        host: signature.request_host,
        scheme: signature.request_scheme,
        id: bid.id,
        ts: signature.ts,
      })
      assert(
        verify(
          null,
          Buffer.from(canonical),
          publicKey,
          Buffer.from(signature.signature, 'base64url')
        ),
        'Actual outbound auction signature must verify independently'
      )
    }
    console.log(
      `${adapter}: ${hasRuntimeStore ? 'cross-request KV persistence and config separation' : 'typed missing storage with publisher preservation'} passed`
    )
    console.log(
      `${adapter}: discovery, verification and signing admission (${failure}) passed`
    )
  } catch (error) {
    console.error(
      (await readFile(path.join(work, 'runtime.log'), 'utf8')).slice(-6000)
    )
    throw error
  } finally {
    await stopRuntime()
    await log.close()
  }
}

try {
  const originPort = await listen(origin)
  await runVariant(originPort, true)
  if (!values['only-bridge']) await runVariant(originPort, false)
  if (adapter === 'spin' && !values['only-bridge']) {
    await runVariant(originPort, true, 'missing-metadata')
    await runVariant(originPort, true, 'missing-private-key')
  }
} finally {
  await stopRuntime()
  origin.closeAllConnections()
  if (origin.listening) await new Promise((resolve) => origin.close(resolve))
  await rm(workspace, { recursive: true, force: true })
  process.off('SIGINT', interrupt)
  process.off('SIGTERM', interrupt)
}
