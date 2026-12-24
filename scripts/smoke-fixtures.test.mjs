import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { after, test } from 'node:test'

import {
  FixtureError,
  canonicalJson,
  checkHeaders,
  copyArtifacts,
  mutateEnvelope,
  parseJson,
  parseTomlString,
  readFastlyEnvelope,
  setFastlyLoggingLevel,
  writeFastlyEnvelope,
} from './smoke-fixtures.mjs'

const scratch = mkdtempSync(path.join(tmpdir(), 'smoke-fixtures-'))
after(() => rmSync(scratch, { recursive: true, force: true }))

function envelope(data) {
  const sha256 = createHash('sha256').update(canonicalJson(data)).digest('hex')
  return JSON.stringify({ data, sha256, version: 1 })
}

const DATA = {
  publisher: { domain: 'publisher.example.com' },
  handlers: [{ path: '^/_ts/admin' }],
}

test('canonical JSON sorts nested keys without whitespace', () => {
  assert.equal(
    canonicalJson({ b: [1, { d: 'x', c: 2 }], a: true }),
    '{"a":true,"b":[1,{"c":2,"d":"x"}]}'
  )
})

test('canonical JSON keeps each number as the encoder wrote it', () => {
  assert.equal(
    canonicalJson(parseJson('{"rate":0.0,"limits":[1.50,2,-3e2]}')),
    '{"limits":[1.50,2,-3e2],"rate":0.0}'
  )
})

test('tampering changes the payload but keeps the CLI digest', () => {
  const source = envelope(DATA)
  const changed = JSON.parse(mutateEnvelope(source, 'tampered'))
  assert.notDeepEqual(changed.data, DATA)
  assert.equal(changed.sha256, JSON.parse(source).sha256)
  assert.notEqual(changed.sha256, JSON.parse(envelope(changed.data)).sha256)
})

test('valid envelope mutation re-hashes the changed data', () => {
  for (const [mode, check] of [
    ['invalid', (data) => data.publisher.domain === ''],
    ['legacy-tls', (data) => data.proxy.certificate_check === false],
    ['hostile', (data) => data.handlers[0].path === '^/' && 'set-cookie' in data.response_headers],
  ]) {
    const mutated = JSON.parse(mutateEnvelope(envelope(structuredClone(DATA)), mode))
    assert.ok(check(mutated.data), `should apply the ${mode} mutation`)
    assert.equal(
      mutated.sha256,
      createHash('sha256').update(canonicalJson(mutated.data)).digest('hex'),
      `should re-hash the ${mode} data`
    )
  }
})

test('an envelope whose digest does not match is rejected', () => {
  const stale = JSON.stringify({ data: DATA, sha256: '0'.repeat(64), version: 1 })
  assert.throws(() => mutateEnvelope(stale, 'invalid'), FixtureError)
  assert.throws(() => mutateEnvelope(envelope(DATA), 'example'), /unknown mutation/)
})

test('TOML literal and basic strings parse, other values fail', () => {
  assert.equal(parseTomlString(`'{"a":"b\\n"}'`), '{"a":"b\\n"}')
  assert.equal(parseTomlString('"a\\"b\\\\c\\u0041\\U0001F600" # note'), 'a"b\\cA\u{1F600}')
  assert.throws(() => parseTomlString("'''multi'''"), FixtureError)
  assert.throws(() => parseTomlString('42'), FixtureError)
})

test('the Fastly envelope reads from and writes to only its config-store value', () => {
  const value = '{"data":{"a":"x"},"sha256":"y"}'
  const source = [
    '[local_server.config_stores.other.contents]',
    "trusted_server_config = 'decoy'",
    '[local_server.config_stores.trusted_server_config]',
    'format = "inline-toml"',
    '[local_server.config_stores.trusted_server_config.contents]',
    `trusted_server_config = '${value}'`,
    '',
  ].join('\n')
  assert.throws(() => writeFastlyEnvelope(source, value), /found 2/)
  const single = source.replace("trusted_server_config = 'decoy'\n", '')
  assert.equal(readFastlyEnvelope(single), value)
  const replaced = '{"data":{"a":"\'z\'"},"sha256":"w"}'
  assert.equal(readFastlyEnvelope(writeFastlyEnvelope(single, replaced)), replaced)
})

test('the Fastly logging level is replaced or added once', () => {
  const added = setFastlyLoggingLevel('name = "example"\n', 'off')
  assert.match(added, /\[local_server\.config_stores\.edgezero_logging\.contents\]\nEDGEZERO__LOGGING__LEVEL = "off"\n$/)
  const replaced = setFastlyLoggingLevel(added, 'info')
  assert.equal(replaced.match(/EDGEZERO__LOGGING__LEVEL/g).length, 1)
  assert.match(replaced, /EDGEZERO__LOGGING__LEVEL = "info"/)
})

test('probe headers need the status, type and no-store, and no cookie', () => {
  const head = (extra) =>
    Buffer.from(`HTTP/1.1 503 Service Unavailable\r\ncontent-type: text/plain\r\ncache-control: no-store\r\n${extra}\r\n`)
  checkHeaders(head(''), '503', 'text/plain')
  assert.throws(() => checkHeaders(head(''), '200', 'text/plain'), /expected status 200/)
  assert.throws(() => checkHeaders(head('set-cookie: a=b\r\n'), '503', 'text/plain'), /cookie/)
  assert.throws(() => checkHeaders(head('content-type: text/html\r\n'), '503', 'text/plain'), FixtureError)
})

test('only diagnostics are copied, and never from the destination itself', () => {
  const workspace = path.join(scratch, 'workspace')
  const destination = path.join(workspace, 'artifacts')
  mkdirSync(path.join(workspace, 'case'), { recursive: true })
  mkdirSync(destination, { recursive: true })
  for (const name of ['case/app.log', 'case/a.body', 'case/a.headers', 'b-head.wire', 'tool_stderr.txt', 'config.toml']) {
    writeFileSync(path.join(workspace, name), name)
  }
  writeFileSync(path.join(destination, 'old.log'), 'retained')
  copyArtifacts(workspace, destination)
  for (const name of ['case/app.log', 'case/a.body', 'case/a.headers', 'b-head.wire', 'tool_stderr.txt']) {
    assert.ok(existsSync(path.join(destination, name)), `should copy ${name}`)
  }
  assert.ok(!existsSync(path.join(destination, 'config.toml')), 'should leave config out')
  assert.ok(!existsSync(path.join(destination, 'artifacts')), 'should not copy into itself')
})
