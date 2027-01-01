#!/usr/bin/env node
// Fixtures for the adapter smoke scripts, run with the pinned Node.
//
// Each subcommand does one bounded job for `smoke-*.sh` and exits non-zero
// with a message when its input is not the fixture it expects.

import { createHash } from 'node:crypto'
import {
  copyFileSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  writeFileSync,
} from 'node:fs'
import { createServer } from 'node:http'
import { connect } from 'node:net'
import path from 'node:path'

const USAGE = `Usage: smoke-fixtures.mjs <command> [arguments]

Commands:
  origin <port> <directory>              Serve <directory> on 127.0.0.1:<port>
  copy-artifacts <workspace> <dest>      Copy retained diagnostics to <dest>
  mutate-envelope <mode>                 Mutate the SMOKE_ENVELOPE blob envelope
  head-probe <url> <prefix> <status> <content-type>
                                         Check a probe's headers and raw HEAD
  fastly-logging-level <manifest> <level>
                                         Set the local Fastly logging level
  fastly-read-envelope <fastly.toml>     Print the local config-store envelope
  fastly-write-envelope <source> <dest>  Write SMOKE_ENVELOPE into a copy
  spin-read-envelope <database>          Print Spin's local config entry
  spin-write-envelope <database>         Replace it with SMOKE_ENVELOPE`

/** An input that is not the expected fixture. */
export class FixtureError extends Error {}

function fail(message) {
  throw new FixtureError(message)
}

/**
 * Parses JSON, keeping each number's source text.
 *
 * The Rust encoder writes `0.0` for a float, which a plain parse would turn
 * into `0` and so change the canonical bytes.
 */
export function parseJson(source) {
  return JSON.parse(source, (_key, value, context) =>
    typeof value === 'number' ? JSON.rawJSON(context.source) : value
  )
}

/**
 * Compact JSON with sorted keys and numbers as written.
 *
 * For the generated fixture's ASCII strings this matches the blob envelope's
 * canonical v1 encoding.
 */
export function canonicalJson(value) {
  if (JSON.isRawJSON(value)) return JSON.stringify(value)
  if (Array.isArray(value)) return `[${value.map(canonicalJson).join(',')}]`
  if (value !== null && typeof value === 'object') {
    const fields = Object.keys(value)
      .sort()
      .map((key) => `${JSON.stringify(key)}:${canonicalJson(value[key])}`)
    return `{${fields.join(',')}}`
  }
  return JSON.stringify(value)
}

function digest(data) {
  return createHash('sha256').update(canonicalJson(data)).digest('hex')
}

/** Applies one named mutation to a blob envelope and preserves a stale digest only for tampering. */
export function mutateEnvelope(source, mode) {
  const envelope = parseJson(source)
  const data = envelope.data
  if (digest(data) !== envelope.sha256) fail('fixture canonicalization mismatch')
  if (mode === 'tampered') {
    data.handlers[0].path = '^/'
    return JSON.stringify(envelope)
  }
  if (mode === 'invalid') {
    data.publisher.domain = ''
  } else if (mode === 'legacy-tls') {
    data.proxy ??= {}
    data.proxy.certificate_check = false
  } else if (mode === 'hostile') {
    data.handlers[0].path = '^/'
    data.response_headers = {
      'cache-control': 'public, max-age=9999',
      'content-type': 'application/x-smoke-hostile',
      'set-cookie': 'smoke-private-sentinel=1',
      'www-authenticate': 'Basic realm="smoke-private-sentinel"',
    }
  } else {
    fail(`unknown mutation: ${mode}`)
  }
  envelope.sha256 = digest(data)
  return JSON.stringify(envelope)
}

/** Files the smoke scripts retain after a run. */
function isArtifact(name) {
  return (
    ['.log', '.body', '.headers', '.wire'].includes(path.extname(name)) ||
    name.endsWith('_stderr.txt')
  )
}

/** Copies retained diagnostics from `workspace` to `destination`, keeping their layout. */
export function copyArtifacts(workspace, destination) {
  const skip = realpathSync(destination)
  const walk = (directory) => {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      const source = path.join(directory, entry.name)
      const resolved = realpathSync(source)
      if (resolved === skip || resolved.startsWith(`${skip}${path.sep}`)) continue
      if (entry.isDirectory()) {
        walk(source)
      } else if (entry.isFile() && isArtifact(entry.name)) {
        const target = path.join(destination, path.relative(workspace, source))
        mkdirSync(path.dirname(target), { recursive: true })
        copyFileSync(source, target)
      }
    }
  }
  walk(workspace)
}

/** Checks a probe response head: status, content type, and no cookie or challenge. */
export function checkHeaders(raw, status, contentType) {
  const lines = raw.toString('latin1').trim().split('\r\n')
  const found = lines[0].split(/\s+/)[1]
  if (found !== status) fail(`expected status ${status}: ${lines[0]}`)
  const headers = new Map()
  for (const line of lines.slice(1)) {
    const colon = line.indexOf(':')
    if (colon < 0) continue
    const name = line.slice(0, colon).toLowerCase()
    headers.set(name, [...(headers.get(name) ?? []), line.slice(colon + 1).trim()])
  }
  const exactly = (name, value) => {
    const values = headers.get(name) ?? []
    if (values.length !== 1 || values[0] !== value) {
      fail(`expected ${name}: ${value}, found ${JSON.stringify(values)}`)
    }
  }
  exactly('content-type', contentType)
  exactly('cache-control', 'no-store')
  if (headers.has('set-cookie') || headers.has('www-authenticate')) {
    fail(`probe must not set a cookie or challenge: ${lines.join(' | ')}`)
  }
}

/** Sends a raw HEAD and returns every byte the server wrote before closing. */
function rawHead(url) {
  const target = new URL(url)
  return new Promise((resolve, reject) => {
    const chunks = []
    const socket = connect({ host: target.hostname, port: Number(target.port) })
    socket.setTimeout(10_000, () => socket.destroy(new Error(`HEAD ${url} timed out`)))
    socket.on('connect', () => {
      socket.write(
        `HEAD ${target.pathname}${target.search} HTTP/1.1\r\nHost: ${target.host}\r\nConnection: close\r\n\r\n`
      )
    })
    socket.on('data', (chunk) => chunks.push(chunk))
    socket.on('end', () => resolve(Buffer.concat(chunks)))
    socket.on('error', reject)
  })
}

async function headProbe(url, prefix, status, contentType) {
  checkHeaders(readFileSync(`${prefix}.headers`), status, contentType)
  const wire = await rawHead(url)
  writeFileSync(`${prefix}-head.wire`, wire)
  const end = wire.indexOf('\r\n\r\n')
  if (end < 0) fail('HEAD response has no complete head')
  checkHeaders(wire.subarray(0, end), status, contentType)
  const body = wire.length - end - 4
  if (body !== 0) fail(`HEAD returned ${body} bytes on the wire`)
}

const CONTENT_TYPES = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css' }

/**
 * Serves `directory` for GET and HEAD, logging one quoted request line per request.
 *
 * `smoke_origin_count` counts those lines, so a probe that reaches the origin shows.
 */
function serveOrigin(port, directory) {
  const root = realpathSync(directory)
  const server = createServer((request, response) => {
    let status = 200
    let body = Buffer.alloc(0)
    if (request.method !== 'GET' && request.method !== 'HEAD') {
      status = 501
    } else {
      try {
        const pathname = decodeURIComponent(new URL(request.url, 'http://127.0.0.1').pathname)
        const file = path.join(
          root,
          pathname.endsWith('/') ? `${pathname}index.html` : pathname
        )
        if (!realpathSync(file).startsWith(`${root}${path.sep}`)) throw new Error('outside root')
        body = readFileSync(file)
        response.setHeader(
          'content-type',
          CONTENT_TYPES[path.extname(file)] ?? 'application/octet-stream'
        )
      } catch {
        status = 404
      }
    }
    process.stderr.write(
      `127.0.0.1 - - [${new Date().toUTCString()}] "${request.method} ${request.url} HTTP/${request.httpVersion}" ${status} -\n`
    )
    response.statusCode = status
    response.setHeader('content-length', body.length)
    response.end(body)
  })
  server.listen(Number(port), '127.0.0.1')
}

/** Finds one key's value line inside one TOML table. */
function tomlValueLine(source, table, key) {
  let inside = false
  for (const line of source.split(/\r?\n/)) {
    const header = line.trim().match(/^\[([^[\]]+)\]$/)
    if (header) {
      inside = header[1].trim() === table
      continue
    }
    const assignment = line.match(/^\s*([A-Za-z0-9_-]+)\s*=\s*(.*)$/)
    if (inside && assignment?.[1] === key) return assignment[2]
  }
  return fail(`no ${key} in [${table}]`)
}

/**
 * Parses a single-line TOML string value: a basic or literal string.
 *
 * Fails on anything else, rather than guess at multi-line or non-string values.
 */
export function parseTomlString(value) {
  const literal = value.match(/^'([^']*)'\s*(?:#.*)?$/)
  if (literal) return literal[1]
  const basic = value.match(/^"((?:[^"\\]|\\.)*)"\s*(?:#.*)?$/)
  if (!basic) return fail('expected a single-line TOML string')
  return basic[1].replace(/\\(u[0-9A-Fa-f]{4}|U[0-9A-Fa-f]{8}|.)/g, (_, escape) => {
    const simple = { b: '\b', t: '\t', n: '\n', f: '\f', r: '\r', '"': '"', '\\': '\\' }
    if (escape.length === 1) {
      if (!(escape in simple)) fail(`invalid TOML escape \\${escape}`)
      return simple[escape]
    }
    return String.fromCodePoint(Number.parseInt(escape.slice(1), 16))
  })
}

const FASTLY_CONFIG_TABLE = 'local_server.config_stores.trusted_server_config.contents'

/** Reads the config-store envelope the CLI wrote into a local Fastly manifest. */
export function readFastlyEnvelope(source) {
  return parseTomlString(tomlValueLine(source, FASTLY_CONFIG_TABLE, 'trusted_server_config'))
}

/** Replaces the one config-store value in a local Fastly manifest. */
export function writeFastlyEnvelope(source, envelope) {
  const pattern = /^(\s*trusted_server_config\s*=).*$/gm
  const count = source.match(pattern)?.length ?? 0
  if (count !== 1) fail(`expected exactly one config-store value, found ${count}`)
  return source.replace(pattern, (_, assignment) => `${assignment} ${JSON.stringify(envelope)}`)
}

/** Sets or adds the managed logger level in a local Fastly manifest. */
export function setFastlyLoggingLevel(source, level) {
  const line = `EDGEZERO__LOGGING__LEVEL = "${level}"`
  const existing = /^EDGEZERO__LOGGING__LEVEL =.*$/m
  if (existing.test(source)) return source.replace(existing, line)
  return `${source}\n[local_server.config_stores.edgezero_logging]\nformat = "inline-toml"\n[local_server.config_stores.edgezero_logging.contents]\n${line}\n`
}

async function spinDatabase(file) {
  const { DatabaseSync } = await import('node:sqlite')
  return new DatabaseSync(file)
}

async function readSpinEnvelope(file) {
  const database = await spinDatabase(file)
  try {
    const row = database
      .prepare('SELECT value FROM spin_key_value WHERE store = ? AND key = ?')
      .get('default', 'trusted_server_config')
    if (!row) fail('no CLI-produced config entry')
    return typeof row.value === 'string' ? row.value : Buffer.from(row.value).toString('utf8')
  } finally {
    database.close()
  }
}

async function writeSpinEnvelope(file, envelope) {
  const database = await spinDatabase(file)
  try {
    const { changes } = database
      .prepare('UPDATE spin_key_value SET value = ? WHERE store = ? AND key = ?')
      .run(Buffer.from(envelope, 'utf8'), 'default', 'trusted_server_config')
    if (changes !== 1) fail('expected exactly one CLI-produced config entry')
  } finally {
    database.close()
  }
}

function envelopeInput() {
  const envelope = process.env.SMOKE_ENVELOPE
  if (envelope === undefined) fail('SMOKE_ENVELOPE is not set')
  return envelope
}

async function main(command, args) {
  switch (command) {
    case 'origin':
      return serveOrigin(args[0], args[1])
    case 'copy-artifacts':
      return copyArtifacts(args[0], args[1])
    case 'mutate-envelope':
      return process.stdout.write(`${mutateEnvelope(envelopeInput(), args[0])}\n`)
    case 'head-probe':
      return headProbe(args[0], args[1], args[2], args[3])
    case 'fastly-logging-level':
      return writeFileSync(args[0], setFastlyLoggingLevel(readFileSync(args[0], 'utf8'), args[1]))
    case 'fastly-read-envelope':
      return process.stdout.write(`${readFastlyEnvelope(readFileSync(args[0], 'utf8'))}\n`)
    case 'fastly-write-envelope':
      return writeFileSync(
        args[1],
        writeFastlyEnvelope(readFileSync(args[0], 'utf8'), envelopeInput())
      )
    case 'spin-read-envelope':
      return process.stdout.write(`${await readSpinEnvelope(args[0])}\n`)
    case 'spin-write-envelope':
      return writeSpinEnvelope(args[0], envelopeInput())
    default:
      return fail(USAGE)
  }
}

if (import.meta.main) {
  try {
    await main(process.argv[2], process.argv.slice(3))
  } catch (error) {
    process.stderr.write(`smoke-fixtures: ${error.message}\n`)
    process.exitCode = 1
  }
}
