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
    ts: { type: 'string' },
    runtime: { type: 'string' },
    'wasm-bindgen': { type: 'string', default: 'wasm-bindgen' },
    'target-dir': { type: 'string' },
    artifact: { type: 'string' },
    'only-bridge': { type: 'boolean', default: false },
  },
})
const [adapter] = positionals
assert(
  positionals.length === 1 &&
    ['axum', 'cloudflare', 'spin', 'fastly'].includes(adapter)
)
assert(values.runtime, 'Supply --runtime with the local runtime executable')
assert(!values['only-bridge'] || (adapter === 'spin' && !values.ts))
assert(adapter !== 'axum' || values.ts, 'Axum requires --ts for key rotation')
assert(
  adapter !== 'fastly' || (values.artifact && !values.ts),
  'Fastly requires --artifact and simulated management state'
)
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
  // macOS may briefly deny group signals while Wrangler descendants exit.
  // Retry after reaping the launcher, and still report persistent failures.
  try {
    signalRuntime('SIGKILL')
  } catch (error) {
    if (process.platform !== 'darwin' || error.code !== 'EPERM') throw error
    await delay(100)
    signalRuntime('SIGKILL')
  }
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
      ...(values.ts
        ? {
            keyring: true,
            config_store_id: 'jwks_store',
            secret_store_id: 'signing_keys',
          }
        : {
            config_store_id: 'fixture-signing-config',
            secret_store_id: 'fixture-signing-secrets',
          }),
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
    `${route} returned ${response.status}${values.ts ? '' : ': ' + body}`
  )
  return body
}

async function auction(port, canSign, kid, verificationKey) {
  const beforeBid = bidderRequests.length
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
    assert.equal(signature?.kid, kid)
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
        verificationKey,
        Buffer.from(signature.signature, 'base64url')
      ),
      'Actual outbound auction signature must verify independently'
    )
    return { payload: canonical, kid, signature: signature.signature }
  }
}

async function checkSignature(port, signed, expected) {
  const result = JSON.parse(
    await request(port, '/verify-signature', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(signed),
    })
  )
  assert.equal(result.verified, expected, `Verification for ${signed.kid}`)
}

async function checkRotation(port, stage, rotation) {
  if (stage === 'malformed') {
    await request(port, '/ready', {}, 503)
    return
  }
  assert.equal(await request(port, '/ready'), 'ready')
  const discovery = await request(port, '/.well-known/trusted-server.json')
  for (const { seed } of JSON.parse(rotation.secret).keys) {
    assert(
      !discovery.includes(seed),
      'Discovery must never include a private seed'
    )
  }
  const { keys } = JSON.parse(discovery).jwks
  const expected =
    stage === 'initial'
      ? ['key-a']
      : stage === 'overlap'
        ? ['key-a', 'key-b']
        : ['key-b']
  assert.deepEqual(keys.map((key) => key.kid).sort(), expected)
  for (const key of keys) {
    assert.deepEqual(Object.keys(key).sort(), ['alg', 'crv', 'kid', 'kty', 'x'])
    assert.equal(key.alg, 'EdDSA')
    assert.equal(key.crv, 'Ed25519')
    assert.equal(key.kty, 'OKP')
    const original = rotation.publicKeys.get(key.kid)
    if (original)
      assert.deepEqual(
        key,
        original,
        'Reload must preserve an existing public key'
      )
    else rotation.publicKeys.set(key.kid, key)
  }
  const kid = expected.at(-1)
  const key = keys.find((key) => key.kid === kid)
  const signed = await auction(port, true, kid, { key, format: 'jwk' })
  await checkSignature(port, signed, true)
  await checkSignature(
    port,
    { ...signed, payload: signed.payload + '-tampered' },
    false
  )
  for (const previous of rotation.signatures) {
    await checkSignature(port, previous, expected.includes(previous.kid))
  }
  rotation.signatures.push(signed)
}

// Viceroy reads static local stores. Model the three post-management snapshots
// and exercise the production binary. Fastly management writes have a separate
// scripted test in the adapter.
async function runFastlySnapshots(originPort) {
  const pairs = ['key-a', 'key-b'].map((kid) => {
    const pair = generateKeyPairSync('ed25519')
    const seed = Buffer.from(
      pair.privateKey.export({ format: 'jwk' }).d,
      'base64url'
    ).toString('base64')
    return {
      kid,
      seed,
      publicKey: {
        ...pair.publicKey.export({ format: 'jwk' }),
        kid,
        alg: 'EdDSA',
      },
    }
  })
  const rotation = {
    signatures: [],
    publicKeys: new Map(),
    secret: JSON.stringify({ keys: pairs }),
  }
  for (const stage of ['initial', 'overlap', 'retired']) {
    const stored = stage === 'initial' ? pairs.slice(0, 1) : pairs
    const active = stage === 'retired' ? pairs.slice(1) : stored
    rotation.manifest = [
      'manifest_version = 3',
      'name = "signing-fixture"',
      'language = "rust"',
      '[local_server.kv_stores]',
      'trusted_server_kv = []',
      ...Object.entries(secrets).map(
        ([key, value]) =>
          `[[local_server.secret_stores.trusted_server_secrets]]\nkey = "${key}"\ndata = "${value}"`
      ),
      ...stored.map(
        ({ kid, seed }) =>
          `[[local_server.secret_stores.signing_keys]]\nkey = "${kid}"\ndata = "${seed}"`
      ),
      '[local_server.config_stores.jwks_store]',
      'format = "inline-toml"',
      '[local_server.config_stores.jwks_store.contents]',
      `current-kid = "${active.at(-1).kid}"`,
      `active-kids = "${active.map((key) => key.kid).join(',')}"`,
      ...stored.map(
        ({ kid, publicKey }) => `${kid} = '${JSON.stringify(publicKey)}'`
      ),
      '[local_server.config_stores.trusted_server_config]',
      'format = "inline-toml"',
      '[local_server.config_stores.trusted_server_config.contents]',
      '',
    ].join('\n')
    await runVariant(originPort, stage, rotation)
  }
  console.log(
    'fastly: signing, overlap and retirement with local stores passed'
  )
}

async function runRotation(originPort) {
  const file = path.join(workspace, 'keys.json')
  const rotation = { signatures: [], publicKeys: new Map() }
  for (const [stage, operation, kid] of [
    ['initial', 'rotate', 'key-a'],
    ['overlap', 'rotate', 'key-b'],
    ['retired', 'deactivate', 'key-a'],
  ]) {
    const args = ['keys', operation, '--keyring', file, '--kid', kid]
    if (stage === 'initial') args.push('--init')
    await execute(values.ts, args, {
      timeout: 10000,
      env: { PATH: process.env.PATH, HOME: process.env.HOME },
    })
    rotation.secret = await readFile(file, 'utf8')
    await runVariant(originPort, stage, rotation)
  }
  assert(
    JSON.parse(rotation.secret).keys.some(
      (key) => key.kid === 'key-a' && !key.active
    ),
    'Soft retirement must retain A'
  )
  rotation.secret = '{'
  await runVariant(originPort, 'malformed', rotation)
  console.log(
    `${adapter}: CLI key rotation, overlap, retirement and invalid secret passed`
  )
}

async function runVariant(originPort, variant = 'none', rotation) {
  const work = path.join(workspace, variant)
  await mkdir(work, { recursive: true })
  const port = await availablePort()
  const blob = envelope(originPort, port)
  const bindings = {}
  let args
  if (adapter === 'fastly') {
    const config = path.join(work, 'fastly.toml')
    await writeFile(
      config,
      rotation.manifest + `trusted_server_config = '${blob}'\n`,
      { mode: 0o600 }
    )
    args = ['--addr', `127.0.0.1:${port}`, '-C', config, artifact]
  } else if (adapter === 'axum') {
    await writeFile(
      path.join(work, 'local-config-trusted_server_config.json'),
      JSON.stringify({ trusted_server_config: blob })
    )
    Object.assign(bindings, {
      EDGEZERO__ADAPTER__HOST: '127.0.0.1',
      EDGEZERO__ADAPTER__PORT: String(port),
      EDGEZERO__ADAPTER__CONFIG_DIR: work,
      EDGEZERO__ADAPTER__DATA_DIR: work,
      EDGEZERO__ADAPTER__SHUTDOWN_GRACE_SECONDS: '1',
    })
    for (const [key, value] of Object.entries({
      ...secrets,
      request_signing_keys: rotation.secret,
    })) {
      bindings[`EDGEZERO__SECRETS__${key.toUpperCase()}`] = value
    }
    args = []
  } else if (adapter === 'cloudflare') {
    if (rotation) {
      await writeFile(
        path.join(work, '.dev.vars'),
        `request_signing_keys='${rotation.secret.trim()}'\n`,
        { mode: 0o600 }
      )
    }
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
      `name = "runtime-store-fixture"\nmain = "index.js"\ncompatibility_date = "2024-09-23"\ncompatibility_flags = ["cache_option_enabled", "enable_weak_ref", "enable_request_signal"]\n[vars]\n${Object.entries(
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
    if (rotation) {
      const name = variableName(
        'trusted_server_secrets',
        'request_signing_keys'
      )
      variables[name] = ''
      bindings[`SPIN_VARIABLE_${name.toUpperCase()}`] = rotation.secret
    }
    variables[variableName('fixture-secrets', 'secret')] = 'fixture-secret'
    if (variant !== 'missing-private-key')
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
        )}\n[[trigger.http]]\nroute = "/..."\ncomponent = "fixture"\n[component.fixture]\nsource = ${JSON.stringify(artifact)}\nallowed_outbound_hosts = ["http://127.0.0.1:*"]\nkey_value_stores = ["default"]\n[component.fixture.variables]\n${Object.keys(
        variables
      )
        .map((key) => `${key} = "{{ ${key} }}"`)
        .join('\n')}\n`
    )
    const runtime = path.join(work, 'runtime.toml')
    await writeFile(
      runtime,
      '[key_value_store.default]\ntype = "spin"\npath = "default.db"\n'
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
    // Keep a readable, active legacy JWK for retired A to catch stale KV fallback.
    if (variant === 'retired') {
      args.push(
        '--key-value',
        'active-kids=key-a',
        '--key-value',
        `key-a=${JSON.stringify(rotation.publicKeys.get('key-a'))}`
      )
    } else if (variant === 'retained') {
      args.push(
        '--key-value',
        'active-kids=other',
        '--key-value',
        `other=${JSON.stringify({ ...publicJwk, kid: 'other' })}`,
        '--key-value',
        `fixture-kid=${JSON.stringify(publicJwk)}`
      )
    } else if (variant !== 'missing-metadata')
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
      ...bindings,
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
    if (rotation) {
      await checkRotation(port, variant, rotation)
      return
    }
    const probe = (operation) => request(port, `/__runtime-kv/${operation}`)
    if (adapter === 'spin' && variant === 'none') {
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
    for (const operation of ['get', 'put', 'delete'])
      assert.equal(await probe(operation), 'unavailable')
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
      adapter === 'spin' && variant !== 'missing-metadata'
    const discovery = await request(
      port,
      '/.well-known/trusted-server.json',
      {},
      hasPublicMetadata ? 200 : 500
    )
    if (hasPublicMetadata)
      assert.deepEqual(JSON.parse(discovery).jwks.keys, [
        variant === 'retained' ? { ...publicJwk, kid: 'other' } : publicJwk,
      ])
    const payload = 'fictional verification payload'
    const signed = {
      payload,
      signature: sign(null, Buffer.from(payload), privateKey).toString(
        'base64url'
      ),
      kid: 'fixture-kid',
    }
    await checkSignature(
      port,
      signed,
      hasPublicMetadata && variant !== 'retained'
    )
    await checkSignature(
      port,
      { ...signed, payload: payload + '-tampered' },
      false
    )
    await auction(
      port,
      adapter === 'spin' && variant !== 'missing-private-key',
      'fixture-kid',
      publicKey
    )
    console.log(
      `${adapter}: unavailable generic KV with publisher preservation passed`
    )
    console.log(
      `${adapter}: discovery, verification and signing admission (${variant}) passed`
    )
  } catch (error) {
    if (rotation)
      console.error(`${adapter} failed during key rotation (${variant})`)
    else
      console.error(
        (await readFile(path.join(work, 'runtime.log'), 'utf8')).slice(-6000)
      )
    throw error
  } finally {
    try {
      await stopRuntime()
    } finally {
      await log.close()
    }
  }
}

try {
  const originPort = await listen(origin)
  if (adapter === 'fastly') await runFastlySnapshots(originPort)
  else if (values.ts) await runRotation(originPort)
  else {
    await runVariant(originPort)
    if (adapter === 'spin' && !values['only-bridge']) {
      await runVariant(originPort, 'retained')
      await runVariant(originPort, 'missing-metadata')
      await runVariant(originPort, 'missing-private-key')
    }
  }
} finally {
  try {
    await stopRuntime()
  } finally {
    origin.closeAllConnections()
    if (origin.listening) await new Promise((resolve) => origin.close(resolve))
    await rm(workspace, { recursive: true, force: true })
    process.off('SIGINT', interrupt)
    process.off('SIGTERM', interrupt)
  }
}
