#!/usr/bin/env node
// Prove `ts dev proxy --launch chrome` with a kept user data directory and a
// remote debugging port against a real, headed Chrome or Chromium on Linux.
//
// The run uses a disposable HOME, XDG directories, CA and NSS database. It never
// reads or changes the caller's profiles, trust stores or session bus. A local
// HTTP fixture stands in for the upstream. After CDP attaches to the launched
// Chrome, it opens https://example.com through the proxy with the disposable
// CA trusted.
//
// It checks, in order:
//   1. The launched Chrome reports a DevTools endpoint on 127.0.0.1 that answers
//      /json/version and CDP, and the fixture's persistent cookie is stored.
//   2. A second proxy on the same directory exits non-zero with the in-use
//      message and opens no window.
//   3. After Browser.close the profile lock is released. A relaunch on the same
//      directory with a fixed debug port reports that port, and its first
//      request already sends the cookie the fixture issued only to launch 1.
//   4. After SIGINT to the proxy alone, Chrome still answers CDP.
//   5. After Chrome is killed with SIGKILL, the stale lock does not block the
//      next launch.
//
// Requires a built `ts` (`cargo build_cli_linux`), `certutil`, a native Chrome
// or Chromium, and a display (DISPLAY or WAYLAND_DISPLAY). Run it with the
// `.tool-versions` Node, which provides the global WebSocket:
//
//   node scripts/test-linux-dev-proxy-launch.mjs --browser chromium
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'

const COOKIE = 'ts_launch_proof'
const FIXTURE_URL = 'https://example.com/'
const LOOPBACK = '127.0.0.1'.replaceAll('.', '\\.')
// The proxy's endpoint line; both URLs must be on loopback.
const ENDPOINT_LINE = new RegExp(
  `Chrome DevTools listening on (http://${LOOPBACK}:\\d+) ` +
    `\\((ws://${LOOPBACK}:\\d+/devtools/browser/[^)\\s]+)\\)`
)
const { values } = parseArgs({
  options: {
    help: { type: 'boolean' },
    browser: { type: 'string' },
    ts: { type: 'string' },
    logs: { type: 'string' },
  },
})
if (values.help) {
  console.log(
    'Usage: node scripts/test-linux-dev-proxy-launch.mjs --browser <executable> [--ts <path>] [--logs <directory>]'
  )
  process.exit(0)
}
assert(process.platform === 'linux', 'This proof runs on Linux only')
assert(values.browser, 'Supply --browser with a native Chrome or Chromium')
assert(
  process.env.DISPLAY || process.env.WAYLAND_DISPLAY,
  'A display is required: set DISPLAY or WAYLAND_DISPLAY'
)

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const ts = path.resolve(
  values.ts ?? path.join(root, 'target/x86_64-unknown-linux-gnu/debug/ts')
)
assert(fs.existsSync(ts), `ts not found at ${ts}; run cargo build_cli_linux`)
const browser = which(values.browser)
assert(browser, `${values.browser} not found on PATH`)
assert(which('certutil'), 'certutil not found on PATH')
const logs = values.logs
  ? path.resolve(values.logs)
  : fs.mkdtempSync(path.join(os.tmpdir(), 'ts-launch-proof-logs-'))
fs.mkdirSync(logs, { recursive: true })

function which(name) {
  for (const dir of (process.env.PATH ?? '').split(':')) {
    const candidate = path.join(dir || '.', name)
    try {
      fs.accessSync(candidate, fs.constants.X_OK)
      return candidate
    } catch {}
  }
  return null
}

async function waitFor(description, check, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const value = await check()
    if (value) return value
    if (Date.now() > deadline) throw new Error(`timed out: ${description}`)
    await delay(100)
  }
}

// Disposable HOME and XDG directories. The runtime directory is disposable as
// well so Chrome cannot reach the caller's session bus or keyring; only the
// Wayland socket is linked in.
const home = fs.mkdtempSync(path.join(os.tmpdir(), 'ts-launch-proof-'))
const profile = path.join(home, 'kept-profile')
const lockPath = path.join(profile, 'SingletonLock')
const runtime = path.join(home, 'runtime')
fs.mkdirSync(runtime, { mode: 0o700 })
fs.mkdirSync(path.join(home, 'bin'))
fs.symlinkSync(browser, path.join(home, 'bin/google-chrome'))
const env = {
  ...process.env,
  HOME: home,
  XDG_DATA_HOME: path.join(home, 'data'),
  XDG_CONFIG_HOME: path.join(home, 'config'),
  XDG_CACHE_HOME: path.join(home, 'cache'),
  XDG_RUNTIME_DIR: runtime,
  // An unset address would let D-Bus rediscover the caller's bus via X11.
  // Name a nonexistent socket in the disposable runtime to disable autolaunch.
  DBUS_SESSION_BUS_ADDRESS: `unix:path=${path.join(runtime, 'no-session-bus')}`,
  PATH: `${path.join(home, 'bin')}:${process.env.PATH}`,
}
delete env.CHROME_CONFIG_HOME
delete env.chrome_config_home
delete env.CHROME_USER_DATA_DIR
delete env.chrome_user_data_dir
const wayland = process.env.WAYLAND_DISPLAY
if (wayland && !path.isAbsolute(wayland) && process.env.XDG_RUNTIME_DIR) {
  fs.symlinkSync(
    path.join(process.env.XDG_RUNTIME_DIR, wayland),
    path.join(runtime, wayland)
  )
}

const version = execFileSync(browser, ['--version'], {
  env,
  encoding: 'utf8',
}).trim()

// The upstream fixture sets a persistent cookie and records Cookie headers.
const cookieHeaders = []
// Only the first launch may receive the cookie, so a relaunch can only send it
// back if the kept profile stored it.
let issueCookie = true
const fixture = http.createServer((request, response) => {
  const header = request.headers.cookie ?? ''
  cookieHeaders.push(header)
  if (issueCookie && !header.includes(`${COOKIE}=`)) {
    response.setHeader(
      'Set-Cookie',
      `${COOKIE}=1; Max-Age=86400; Path=/; Secure`
    )
  }
  response.setHeader('Content-Type', 'text/html')
  response.end('<h1>TS_LAUNCH_PROOF</h1>')
})
await new Promise((resolve) => fixture.listen(0, '127.0.0.1', resolve))
const fixturePort = fixture.address().port

const proxies = []

// A failed handshake leaves no CDP session. Signal only private groups
// whose leader is still our unreaped child, never a PID from SingletonLock.
function stopActiveGroups() {
  for (const { child, exit } of proxies) {
    if (!exit && child.pid) process.kill(-child.pid, 'SIGKILL')
  }
}

// Detached groups don't receive the terminal's interrupt automatically.
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.once(signal, () => {
    process.exitCode = 1
    stopActiveGroups()
  })
}

function startProxy(label, extra) {
  const log = fs.createWriteStream(path.join(logs, `${label}.log`))
  const child = spawn(
    ts,
    [
      'dev',
      'proxy',
      '--ca-dir',
      path.join(home, 'ca'),
      '--listen',
      '127.0.0.1:0',
      '--map',
      `example.com=origin.example.com:${fixturePort}`,
      '--resolve',
      'origin.example.com:127.0.0.1',
      '--upstream-plaintext',
      '--launch',
      'chrome',
      ...extra,
    ],
    // Own a separate process group so a failure before CDP connects can
    // still stop this proxy and its browser without trusting a lock-file PID.
    { env, detached: true, stdio: ['ignore', 'pipe', 'pipe'] }
  )
  const proxy = { child, output: '', exit: null }
  for (const stream of [child.stdout, child.stderr]) {
    stream.on('data', (chunk) => {
      proxy.output += chunk
      log.write(chunk)
    })
  }
  proxy.exited = new Promise((resolve) =>
    child.on('exit', (code, signal) => {
      proxy.exit = { code, signal }
      resolve(proxy.exit)
    })
  )
  proxy.outputClosed = new Promise((resolve) =>
    child.once('close', () => log.end(resolve))
  )
  proxies.push(proxy)
  return proxy
}

async function stopProxy(proxy) {
  if (proxy.exit) return
  proxy.child.kill('SIGINT')
  await Promise.race([proxy.exited, delay(10_000, null, { ref: false })])
  assert(proxy.exit, 'proxy should stop after SIGINT')
}

async function waitForEndpoint(proxy) {
  const match = await waitFor(
    'Chrome DevTools endpoint',
    () => {
      if (proxy.exit) {
        throw new Error(
          `proxy exited early (${JSON.stringify(proxy.exit)}):\n${proxy.output}`
        )
      }
      return proxy.output.match(ENDPOINT_LINE)
    },
    90_000
  )
  return { http: match[1], ws: match[2] }
}

const sessions = new Set()
async function connect(wsUrl) {
  const socket = new WebSocket(wsUrl)
  await new Promise((resolve, reject) => {
    socket.onopen = resolve
    socket.onerror = () => reject(new Error(`CDP connect failed: ${wsUrl}`))
  })
  let nextId = 0
  const pending = new Map()
  socket.onmessage = (event) => {
    const message = JSON.parse(event.data)
    const waiter = pending.get(message.id)
    if (!waiter) return
    pending.delete(message.id)
    if (message.error) waiter.reject(new Error(JSON.stringify(message.error)))
    else waiter.resolve(message.result)
  }
  socket.onclose = () => {
    sessions.delete(session)
    for (const waiter of pending.values())
      waiter.reject(new Error('CDP closed'))
    pending.clear()
  }
  const session = {
    send(method, params = {}) {
      const id = ++nextId
      socket.send(JSON.stringify({ id, method, params }))
      return new Promise((resolve, reject) => {
        pending.set(id, { resolve, reject })
        setTimeout(() => {
          if (pending.delete(id)) reject(new Error(`CDP timeout: ${method}`))
        }, 10_000).unref()
      })
    },
    close() {
      socket.close()
    },
  }
  sessions.add(session)
  return session
}

async function pageTargets(cdp) {
  const { targetInfos } = await cdp.send('Target.getTargets')
  return targetInfos.filter((target) => target.type === 'page')
}

async function proofCookie(cdp) {
  const { cookies } = await cdp.send('Storage.getCookies')
  return cookies.find(
    (cookie) => cookie.name === COOKIE && cookie.domain === 'example.com'
  )
}

// Attaches over CDP, waits for the mapped page and the stored cookie.
async function attachAndCheck(endpoint) {
  const versionInfo = await (
    await fetch(`${endpoint.http}/json/version`)
  ).json()
  assert.match(versionInfo.Browser, /^(Headless)?Chrome\//)
  assert.equal(versionInfo.webSocketDebuggerUrl, endpoint.ws)
  const cdp = await connect(endpoint.ws)
  const { targetId } = await cdp.send('Target.createTarget', {
    url: FIXTURE_URL,
  })
  await waitFor(`page on ${FIXTURE_URL}`, async () =>
    (await pageTargets(cdp)).some(
      (target) => target.targetId === targetId && target.url === FIXTURE_URL
    )
  )
  await waitFor(`${COOKIE} cookie in the profile`, () => proofCookie(cdp))
  return { cdp, versionInfo }
}

async function closeBrowser(cdp) {
  await cdp.send('Browser.close').catch(() => {})
  cdp.close()
  await waitFor(
    'profile lock released',
    () => {
      try {
        fs.lstatSync(lockPath)
        return false
      } catch {
        return true
      }
    },
    15_000
  )
}

async function freePort() {
  const server = net.createServer()
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const { port } = server.address()
  await new Promise((resolve) => server.close(resolve))
  return port
}

// Only signal a direct child we still own. A PID read from SingletonLock
// could already have been recycled by the time cleanup runs.
async function leaveStaleLock() {
  const child = spawn(
    browser,
    [
      '--no-first-run',
      '--no-default-browser-check',
      `--user-data-dir=${profile}`,
      'about:blank',
    ],
    { env, stdio: 'ignore' }
  )
  const exited = new Promise((resolve) => child.once('exit', resolve))
  try {
    await waitFor('owned browser to take the lock', () => {
      assert.equal(
        child.exitCode,
        null,
        'browser exited before taking the lock'
      )
      return (
        fs.existsSync(path.join(profile, 'Local State')) &&
        fs.lstatSync(lockPath, { throwIfNoEntry: false })?.isSymbolicLink() &&
        fs.readlinkSync(lockPath) === `${os.hostname()}-${child.pid}`
      )
    })
  } finally {
    child.kill('SIGKILL')
    await exited
  }
  assert(fs.lstatSync(lockPath).isSymbolicLink(), 'stale lock should remain')
}

const keptArgs = ['--chrome-user-data-dir', profile, '--chrome-debug-port', '0']
try {
  const ca = execFileSync(
    ts,
    ['dev', 'proxy', '--ca-dir', path.join(home, 'ca'), 'ca', 'install'],
    { env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }
  )
  fs.writeFileSync(path.join(logs, 'ca-install.log'), ca)

  // 1. First launch: endpoint, CDP attach, cookie stored.
  const first = startProxy('launch-1', keptArgs)
  const firstEndpoint = await waitForEndpoint(first)
  assert.match(first.output, /Chrome user data dir: .* \(kept\)/)
  const { cdp: firstCdp, versionInfo } = await attachAndCheck(firstEndpoint)
  console.log(`launch: ${firstEndpoint.http} ${versionInfo.Browser}`)

  // 2. A second proxy on the same directory must refuse, without a window.
  const pagesBefore = (await pageTargets(firstCdp)).length
  const second = startProxy('launch-in-use', [
    '--chrome-user-data-dir',
    profile,
  ])
  // A refusal should never have launched Chrome, so its output must close.
  const secondExit = await Promise.race([
    Promise.all([second.exited, second.outputClosed]).then(([exit]) => exit),
    delay(15_000, null, { ref: false }),
  ])
  assert(secondExit, 'second proxy should exit and drain output on its own')
  assert.notEqual(secondExit.code, 0, 'second proxy should exit non-zero')
  assert.match(second.output, /Chrome is already using/)
  await delay(1_000)
  assert.equal(
    (await pageTargets(firstCdp)).length,
    pagesBefore,
    'no window or tab should open in the running Chrome'
  )
  console.log('in-use: refused')

  // 3. Clean close, then relaunch on a fixed debug port: the cookie persists
  // and the first request already sends it.
  await closeBrowser(firstCdp)
  await stopProxy(first)
  issueCookie = false
  const requestsBefore = cookieHeaders.length
  const fixedPort = await freePort()
  const third = startProxy('launch-2', [
    '--chrome-user-data-dir',
    profile,
    '--chrome-debug-port',
    String(fixedPort),
  ])
  const thirdEndpoint = await waitForEndpoint(third)
  assert.equal(
    thirdEndpoint.http,
    `http://127.0.0.1:${fixedPort}`,
    'should report the requested fixed port'
  )
  const { cdp: thirdCdp } = await attachAndCheck(thirdEndpoint)
  await waitFor(
    'first request after relaunch',
    () => cookieHeaders.length > requestsBefore
  )
  assert(
    cookieHeaders[requestsBefore].includes(`${COOKIE}=1`),
    `first request after relaunch should send the kept cookie, got ${JSON.stringify(cookieHeaders.slice(requestsBefore))}`
  )
  console.log(`relaunch: cookie kept, fixed port ${fixedPort}`)

  // 4. Signal only the proxy. Terminal Ctrl-C can signal Chrome as well.
  await stopProxy(third)
  await delay(1_000)
  const { product } = await thirdCdp.send('Browser.getVersion')
  assert.match(product, /Chrome\//)
  console.log('proxy stopped: Chrome still running')

  // 5. SIGKILL leaves a stale lock; the next launch must still start.
  await closeBrowser(thirdCdp)
  await leaveStaleLock()
  const fourth = startProxy('launch-after-kill', keptArgs)
  const { cdp: fourthCdp } = await attachAndCheck(await waitForEndpoint(fourth))
  await closeBrowser(fourthCdp)
  await stopProxy(fourth)
  console.log('stale lock: recovered')

  console.log(`PASS: ${version}; logs in ${logs}`)
} finally {
  for (const session of sessions) {
    await session.send('Browser.close').catch(() => {})
    session.close()
  }
  stopActiveGroups()
  // Wait for inherited output to close before deleting the profile.
  await Promise.all(proxies.map((proxy) => proxy.outputClosed))
  fixture.closeAllConnections?.()
  fixture.close()
  fs.rmSync(home, { recursive: true, force: true })
}
