// Exercises production identity routes over the local Wrangler listener.
import assert from 'node:assert/strict'
import { writeFile } from 'node:fs/promises'
import { setTimeout as delay } from 'node:timers/promises'

// Synthetic US National grant and sale opt-out from the native EC lifecycle test.
const GRANT = '__gpp=DBABLA~BVQqAAAAAgA.QA; __gpp_sid=7'
const WITHDRAWAL = { gppString: 'DBABRg~BVVVVVVVVWA.AA', applicableSections: [9] }
const PULL_SOURCE = 'sync.example.com'
const PULL_UID = 'smoke-pull-sync-uid'
const BROWSER = {
  'user-agent': 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/146.0.0.0 Safari/537.36',
  accept: 'text/html',
  'sec-fetch-dest': 'document',
  'sec-fetch-mode': 'navigate',
  'cf-ipcountry': 'US',
  'cf-connecting-ip': '198.51.100.42',
}

const [base, prefix, mode] = process.argv.slice(2)
const authorization = 'Basic ' + Buffer.from(`admin:${process.env.SMOKE_ADMIN_PASSWORD}`).toString('base64')

async function request(label, path, options, waitForListener = false) {
  const deadline = Date.now() + (waitForListener ? 15_000 : 0)
  let response
  while (!response) {
    try {
      response = await fetch(`${base}${path}`, {
        ...options,
        redirect: 'manual',
        signal: AbortSignal.timeout(5000),
      })
    } catch (error) {
      if (error.cause?.code !== 'ECONNREFUSED' || Date.now() >= deadline) throw error
      await delay(100)
    }
  }
  const body = await response.text()
  const setCookies = response.headers.getSetCookie()
  const headers = [
    `HTTP ${response.status} ${response.statusText}`,
    ...Array.from(response.headers, ([key, value]) => `${key}: ${value}`),
  ].join('\r\n')
  await Promise.all([
    writeFile(`${prefix}-${label}.body`, body),
    writeFile(`${prefix}-${label}.headers`, `${headers}\r\n\r\n`),
  ])
  return { status: response.status, body, setCookies }
}

function identityCookies(response) {
  return response.setCookies.filter((cookie) => cookie.startsWith('ts-ec='))
}

function identityValue(cookie) {
  return cookie.slice('ts-ec='.length).split(';', 1)[0]
}

function assertPublisher(response) {
  assert.equal(response.status, 200, 'publisher navigation status')
  assert.ok(response.body.includes('SMOKE_ORIGIN_SENTINEL'), 'publisher navigation did not reach the stub')
}

function adminLookup(label, path = '') {
  return request(label, `/_ts/admin/ec${path}`, { headers: { authorization } })
}

function assertLive(response, ec) {
  assert.equal(response.status, 200, 'authenticated admin record status')
  const record = JSON.parse(response.body)
  assert.equal(record.ec_id, ec, 'admin record did not match the issued cookie')
  assert.equal(record.store, 'trusted_server_kv', 'unexpected identity store')
  assert.equal(record.tombstone, false, 'issued cookie must have a live record')
  assert.equal(record.entry?.consent?.ok, true, 'stored consent must allow the identity')
  assert.equal(record.entry_error, undefined, 'stored identity is not usable')
  return record
}

function assertWithdrawn(response, ec) {
  if (response.status === 404) return
  assert.equal(response.status, 200, 'expected missing record or stored tombstone')
  const record = JSON.parse(response.body)
  assert.equal(record.ec_id, ec, 'withdrawal lookup found the wrong EC')
  assert.equal(record.tombstone, true, 'withdrawn EC is still live in storage')
  assert.equal(record.entry?.consent?.ok, false, 'withdrawal must clear stored consent')
  assert.deepEqual(record.entry?.ids ?? {}, {}, 'withdrawal must remove partner IDs')
}

async function waitFor(message, check) {
  const deadline = Date.now() + 5000
  do {
    if (await check()) return
    await delay(50)
  } while (Date.now() < deadline)
  assert.fail(message)
}

async function assertFollowUp(ec, path) {
  const before = assertLive(await adminLookup('identity-before-follow-up', path), ec)
  assert.equal(before.entry.ids?.[PULL_SOURCE], undefined, 'UID was visible before provider release')
  const release = new URL('/release', process.env.SMOKE_PROVIDER_URL)
  release.searchParams.set('ec_id', ec)
  await waitFor('the replay did not schedule a pull-sync request', async () => {
    const { status } = await fetch(release, {
      method: 'POST',
      headers: { authorization: `Bearer ${process.env.SMOKE_PULL_TOKEN}` },
      signal: AbortSignal.timeout(1000),
    })
    if (status === 404) return false
    assert.equal(status, 204, 'local provider refused to release the held reply')
    return true
  })
  await waitFor('after-response UID was not persisted', async () => {
    const record = assertLive(await adminLookup('identity-follow-up', path), ec)
    return record.entry.ids?.[PULL_SOURCE]?.uid === PULL_UID
  })
}

async function check() {
  const navigation = { headers: { ...BROWSER, cookie: GRANT } }
  if (mode === 'missing-binding') {
    const health = await request('binding-health', '/health', {}, true)
    const page = await request('binding-navigation', '/', navigation)
    for (const response of [health, page]) {
      assert.ok(response.status >= 500 && response.status < 600, `missing shard binding returned ${response.status}, expected 5xx`)
      assert.deepEqual(response.setCookies, [], 'missing shard binding must not set any cookies')
    }
    return
  }

  if (mode === 'records') {
    const unknown = await request('identity-unknown-country', '/', {
      headers: { ...navigation.headers, 'cf-ipcountry': 'XX' },
    })
    assertPublisher(unknown)
    assert.deepEqual(identityCookies(unknown), [], 'unknown country must not authorize a new EC')
  }

  const page = await request('identity-navigation', '/', navigation)
  assertPublisher(page)
  const issued = identityCookies(page)
  if (mode === 'no-store') {
    assert.deepEqual(issued, [], 'no-store navigation must not issue an EC')
    const record = await adminLookup('identity-no-store')
    assert.equal(record.status, 501, 'admin lookup must stay unsupported without storage')
    return
  }

  assert.equal(mode, 'records', 'unknown identity smoke mode')
  assert.equal(issued.length, 1, 'first navigation must issue exactly one EC')
  const ec = identityValue(issued[0])
  assert.ok(ec, 'first navigation must issue a non-empty EC')
  const path = `/${encodeURIComponent(ec)}`
  const cookie = `ts-ec=${ec}; ${GRANT}`
  // Confirm the write immediately on a separate fetch, before performing a replay.
  assertLive(await adminLookup('identity-issued', path), ec)

  const returning = await request('identity-replay', '/', { headers: { ...BROWSER, cookie } })
  assertPublisher(returning)
  assert.deepEqual(identityCookies(returning).map(identityValue), [ec], 'sliding refresh must retain the same live EC')
  // request() awaited the complete publisher response. Only now may the
  // local provider send the UID; then verify the follow-up on another fetch.
  await assertFollowUp(ec, path)
  const afterWrite = await request('identity-after-follow-up', '/', { headers: { ...BROWSER, cookie } })
  assertPublisher(afterWrite)
  assert.deepEqual(identityCookies(afterWrite).map(identityValue), [ec], 'navigation after the follow-up must retain the EC')

  // Send the original grant cookies with the withdrawal snapshot so the test
  // fails if the route doesn't finalize the posted decision.
  const withdrawn = await request('identity-withdrawal', '/_ts/consent', {
    method: 'POST',
    headers: { ...BROWSER, cookie, origin: base, 'content-type': 'application/json' },
    body: JSON.stringify(WITHDRAWAL),
  })
  assert.equal(withdrawn.status, 204, 'withdrawal was not acknowledged')
  const expired = identityCookies(withdrawn)
  assert.equal(expired.length, 1, 'withdrawal must expire the EC once')
  assert.equal(identityValue(expired[0]), '', 'withdrawal must clear the EC value')
  assert.match(expired[0], /;\s*max-age=0(?:;|$)/i, 'withdrawal cookie must expire immediately')
  assertWithdrawn(await adminLookup('identity-withdrawn', path), ec)

  // An eligible replay with the old EC must not resurrect it, even if it
  // still carries the earlier granting consent cookies.
  const stale = await request('identity-stale-replay', '/', { headers: { ...BROWSER, cookie } })
  assertPublisher(stale)
  assert.ok(!identityCookies(stale).some((value) => identityValue(value) === ec), 'withdrawn EC was issued again')
  assertWithdrawn(await adminLookup('identity-withdrawn-after-replay', path), ec)
}

try {
  await check()
} catch (error) {
  process.stderr.write(`Cloudflare identity smoke (${mode}): ${error.message}\n`)
  process.exitCode = 1
}
