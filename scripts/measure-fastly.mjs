// Local, sequential publisher measurements. See the #855 plan for the comparison protocol.
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import { createHash, generateKeyPairSync, verify } from 'node:crypto'
import { once } from 'node:events'
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { readFastlyEnvelope } from './smoke-fixtures.mjs'

const root = resolve(import.meta.dirname, '..')
const sha = (bytes) => createHash('sha256').update(bytes).digest('hex')

export function checkSequence(rows, reuse, seen) {
  assert.equal(rows.length, reuse ? 5 : 1)
  const { instance } = rows[0]
  assert.ok(
    instance && instance !== 'unavailable' && !seen.has(instance),
    'expected a new guest'
  )
  for (const [index, row] of rows.entries()) {
    assert.equal(row.instance, instance, 'guest changed')
    assert.equal(row.ordinal, index + 1, 'missing or intervening request')
    assert.equal(row.builds, 1, 'expected exactly one successful build')
  }
  seen.add(instance)
}

export function summary(values) {
  const sorted = values.toSorted((a, b) => a - b)
  const n = sorted.length
  assert.ok(n > 0)
  return {
    n,
    median: (sorted[Math.floor((n - 1) / 2)] + sorted[Math.floor(n / 2)]) / 2,
    p95: sorted[Math.ceil(n * 0.95) - 1],
  }
}

function configure(dir, origin, listener, mode, key) {
  const ts = resolve(process.env.TS_BIN ?? join(root, 'target/debug/ts'))
  const app = join(dir, 'trusted-server.toml')
  const manifest = join(dir, 'crates/trusted-server-adapter-fastly/fastly.toml')
  for (const name of [
    'edgezero.toml',
    'crates/trusted-server-adapter-spin/spin.toml',
    'crates/trusted-server-adapter-fastly/fastly.toml',
  ]) {
    mkdirSync(dirname(join(dir, name)), { recursive: true })
    copyFileSync(join(root, name), join(dir, name))
  }
  const auction = ['signed', 'unsigned'].includes(mode)
  const esi = ['esi', 'private', 'bypass'].includes(mode)
  let config = readFileSync(join(root, 'trusted-server.example.toml'), 'utf8')
    .replace('https://prebid.example.com/openrtb2/auction', origin + '/bid')
    .replace(
      '[creative_opportunities]',
      '[creative_opportunities]\nassembly_mode = "' +
        (esi ? 'esi' : 'inline') +
        '"'
    )
  config += '\n[debug]\nsandbox_metrics_enabled = true\n'
  if (auction) {
    config = config
      .replace(
        '[integrations.prebid]\nenabled = false',
        '[integrations.prebid]\nenabled = true\nexternal_bundle_url = "https://assets.example.com/prebid.js"'
      )
      .replace(
        '\n[proxy]\n',
        '\n[proxy]\nallowed_domains = ["assets.example.com", "127.0.0.1"]\n'
      )
    config +=
      '\n[[creative_opportunities.slot]]\nid = "example-slot"\npage_patterns = ["/article"]\nformats = [{width=300,height=250}]\n'
    if (mode === 'signed')
      config +=
        '\n[request_signing]\nenabled = true\nconfig_store_id = "fixture-config"\nsecret_store_id = "fixture-secret"\n'
  }
  writeFileSync(app, config)
  const env = {
    PATH: process.env.PATH,
    HOME: dir,
    TRUSTED_SERVER__PUBLISHER__DOMAIN: '127.0.0.1',
    TRUSTED_SERVER__PUBLISHER__COOKIE_DOMAIN: '127.0.0.1',
    TRUSTED_SERVER__PUBLISHER__ORIGIN_URL: origin,
    TRUSTED_SERVER__PUBLISHER__PUBLIC_ORIGIN: listener,
    TRUSTED_SERVER__AUCTION__ENABLED: String(auction),
    TRUSTED_SERVER__INTEGRATIONS__DIDOMI__ENABLED: String(auction),
  }
  execFileSync(
    ts,
    [
      'config',
      'push',
      '--adapter',
      'fastly',
      '--local',
      '--yes',
      '--no-diff',
      '--manifest',
      join(dir, 'edgezero.toml'),
      '--app-config',
      app,
    ],
    { cwd: dir, env, timeout: 15000 }
  )
  const { data } = JSON.parse(readFastlyEnvelope(readFileSync(manifest, 'utf8')))
  assert.equal(data.publisher.origin_url, origin)
  assert.deepEqual(Object.keys(data.auction.providers), ['pbs-main'])
  assert.equal(data.auction.providers['pbs-main'].endpoint, origin + '/bid')
  const seed = Buffer.from(
    key.export({ format: 'jwk' }).d,
    'base64url'
  ).toString('base64')
  writeFileSync(
    manifest,
    readFileSync(manifest, 'utf8')
      .replace(
        /(\[\[local_server.secret_stores.signing_keys\]\]\s+key = "[^"]+"\s+data = )"[^"]+"/,
        '$1"' + seed + '"'
      )
      .replace(
        '[local_server.config_stores.trusted_server_config.contents]',
        '$&\nTS__SANDBOX__MAX_REQUESTS = "5"\nTS__SANDBOX__MAX_LIFETIME_MS = "30000"\nTS__SANDBOX__TIMEOUT_MS = "1000"\nTS__SANDBOX__MAX_MEMORY_MIB = "128"'
      )
  )
  return manifest
}

function checkBid(request, mode, key) {
  const ext = request.ext.trusted_server
  if (mode === 'unsigned') return assert.equal(ext.signature, undefined)
  const {
    version,
    kid,
    request_host: host,
    request_scheme: scheme,
    ts,
    signature,
  } = ext
  assert.equal(version, '1.1')
  const payload = JSON.stringify({
    version,
    kid,
    host,
    scheme,
    id: request.id,
    ts,
  })
  assert.ok(
    verify(null, Buffer.from(payload), key, Buffer.from(signature, 'base64url'))
  )
}

async function listen(server) {
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  return 'http://127.0.0.1:' + server.address().port
}

async function run(file, reuse, mode, count, dir) {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519')
  let origins = 0,
    bids = 0,
    bidError
  const origin = createServer(async (req, res) => {
    if (req.url === '/bid') {
      try {
        let body = ''
        for await (const chunk of req) body += chunk
        checkBid(JSON.parse(body), mode, publicKey)
        bids++
        res.writeHead(204)
      } catch (error) {
        bidError = error
        res.writeHead(400)
      }
      return res.end()
    }
    origins++
    res.writeHead(200, {
      'content-type': 'text/html; charset=utf-8',
      'cache-control':
        mode === 'esi' ? 'public, max-age=300' : 'private, no-store',
    })
    res.end(
      '<!doctype html><html><head><title>Example</title></head><body><div id="example-slot">measurement sentinel</div></body></html>'
    )
  })
  const address = await listen(origin)
  let child
  let log = ''
  try {
    const placeholder = createServer()
    const listener = await listen(placeholder)
    placeholder.close()
    await once(placeholder, 'close')
    const manifest = configure(dir, address, listener, mode, privateKey)
    const digest = sha(readFileSync(file))
    child = spawn(
      'viceroy',
      ['--addr', new URL(listener).host, '-C', manifest, file],
      {
        cwd: dir,
        env: { PATH: process.env.PATH, HOME: dir, FASTLY_KEY: 'local-fixture' },
      }
    )
    await once(child, 'spawn')
    for (const stream of [child.stdout, child.stderr])
      stream.on('data', (chunk) => {
        log += chunk
      })
    const seen = new Set(),
      rows = []
    let scripts
    for (let group = 0; group < count; group++) {
      const sequence = []
      for (let index = 0; index < (reuse ? 5 : 1); index++) {
        const beforeOrigins = origins,
          beforeBids = bids
        const url =
          listener + '/article' + (mode === 'esi' ? '?group=' + group : '')
        const headers = {
          'accept-encoding': 'identity',
          'sec-fetch-mode': 'navigate',
          'sec-fetch-dest': 'document',
          accept: 'text/html',
          'user-agent':
            'Mozilla/5.0 (Macintosh) AppleWebKit/605.1.15 Safari/605.1.15',
        }
        if (mode === 'bypass') headers.authorization = 'Bearer fixture'
        let response, start
        for (let attempt = 0; ; attempt++) {
          start = performance.now()
          try {
            response = await fetch(url, {
              headers,
              redirect: 'error',
              signal: AbortSignal.timeout(10000),
            })
            break
          } catch (error) {
            if (
              group ||
              index ||
              attempt > 300 ||
              child.exitCode !== null ||
              error.cause?.code !== 'ECONNREFUSED'
            )
              throw error
            await delay(50)
          }
        }
        const first = performance.now()
        const body = await response.text()
        const end = performance.now()
        const header = (name) => response.headers.get(name)
        assert.equal(response.status, 200)
        assert.match(body, /measurement sentinel[\s\S]*<\/html>/)
        if (bidError) throw bidError
        const urls = [
          ...body.matchAll(/<script\b[^>]*\bsrc="(\/static\/tsjs=[^"]+)"/g),
        ].map((m) => m[1])
        assert.ok(
          urls.some((src) =>
            /^\/static\/tsjs=tsjs-unified\.min\.js\?v=[a-f0-9]{64}$/.test(src)
          ),
          'expected versioned unified tag'
        )
        if (mode === 'signed' || mode === 'unsigned')
          assert.ok(
            urls.some((src) =>
              src.startsWith('/static/tsjs=tsjs-prebid.min.js?v=')
            ),
            'expected deferred Prebid'
          )
        scripts ??= urls
        assert.deepEqual(urls, scripts)
        const cache = header('x-ts-template-cache')
        if (mode === 'esi')
          assert.equal(cache, index === 0 ? 'miss-stored' : 'hit')
        if (mode === 'private') assert.equal(cache, 'bypass-response')
        if (mode === 'bypass') assert.equal(cache, 'bypass-request')
        assert.equal(origins - beforeOrigins, cache === 'hit' ? 0 : 1)
        assert.equal(
          bids - beforeBids,
          Number(['signed', 'unsigned'].includes(mode))
        )
        assert.match(header('cache-control'), /private/)
        assert.match(header('cache-control'), /no-store/)
        const row = {
          instance: header('x-ts-sandbox-instance'),
          ordinal: Number(header('x-ts-sandbox-ordinal')),
          builds: Number(header('x-ts-sandbox-builds')),
          cache,
          headersMs: first - start,
          bodyMs: end - start,
          heap: header('x-ts-sandbox-heap-mib'),
        }
        sequence.push(row)
        await delay(5)
      }
      checkSequence(sequence, reuse, seen)
      rows.push(...sequence)
    }
    const stageRows = () => log.match(/TS855 \d+(?: \w+=\d+)+(?=\r?\n)/g) ?? []
    if (process.env.EXPECT_STAGES === '1') {
      for (
        let attempt = 0;
        attempt < 100 && stageRows().length < rows.length;
        attempt++
      )
        await delay(10)
    }
    const stages = stageRows()
    if (stages.length || process.env.EXPECT_STAGES === '1')
      assert.deepEqual(
        stages.map((s) => Number(s.split(' ')[1])),
        rows.map((r) => r.ordinal)
      )
    for (const src of new Set(scripts)) {
      assert.match(
        src,
        /^\/static\/tsjs=tsjs-[a-z_]+\.min\.js\?v=[0-9a-f]{64}$/
      )
      const script = await fetch(listener + src, {
        headers: { 'accept-encoding': 'identity' },
        redirect: 'error',
        signal: AbortSignal.timeout(10000),
      })
      assert.equal(script.status, 200)
      assert.equal(
        sha(Buffer.from(await script.arrayBuffer())),
        src.split('?v=')[1]
      )
      assert.match(script.headers.get('cache-control'), /immutable/)
    }
    assert.ok(
      !/application body failed after commitment|routed response ended|detached response body source failed/.test(
        log
      ),
      'delivery failed'
    )
    assert.equal(sha(readFileSync(file)), digest)
    const groups = Object.entries(
      Object.groupBy(rows, (row) => row.ordinal + ' ' + row.cache)
    ).map(([group, items]) => ({
      group,
      headersMs: summary(items.map((r) => r.headersMs)),
      bodyMs: summary(items.map((r) => r.bodyMs)),
      heapMiB: [...new Set(items.map((r) => r.heap))],
    }))
    const timings = rows.map(({ headersMs, bodyMs }) => [headersMs, bodyMs])
    return { digest, mode, reuse, origins, bids, groups, timings, stages }
  } catch (error) {
    console.error(
      'Viceroy exit:',
      child?.exitCode,
      'origin requests:',
      origins,
      'bids:',
      bids
    )
    throw error
  } finally {
    if (child?.pid && child.exitCode === null) {
      child.kill()
      await once(child, 'exit')
    }
    origin.closeAllConnections()
    origin.close()
  }
}

if (import.meta.main) {
  const [file, kind, mode = 'inline', size = '30'] = process.argv.slice(2)
  assert.ok(['cold', 'reuse'].includes(kind))
  assert.ok(
    ['inline', 'esi', 'private', 'bypass', 'signed', 'unsigned'].includes(mode)
  )
  assert.ok(Number.isSafeInteger(+size) && +size > 0)
  const dir = mkdtempSync(join(tmpdir(), 'fastly-measure-'))
  try {
    console.log(
      JSON.stringify(
        await run(resolve(file), kind === 'reuse', mode, +size, dir)
      )
    )
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}
