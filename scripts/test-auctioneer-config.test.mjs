import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import {
  mkdtempSync,
  mkdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const SCRIPT = fileURLToPath(
  new URL('./test-auctioneer-config.sh', import.meta.url)
)

function runFixture({
  listed = 20,
  passed = 20,
  ignored = 0,
  listExit = 0,
  testExit = 0,
  summary = true,
  profile = 'core-on',
} = {}) {
  const root = mkdtempSync(path.join(tmpdir(), 'auctioneer-ci-'))
  const bin = path.join(root, 'bin')
  const calls = path.join(root, 'calls.jsonl')
  mkdirSync(bin)
  writeFileSync(
    path.join(bin, 'rustc'),
    '#!/usr/bin/env node\nconsole.log("host: example-host");\n',
    { mode: 0o755 }
  )
  writeFileSync(
    path.join(bin, 'cargo'),
    `#!/usr/bin/env node
const fs = require("node:fs");
const args = process.argv.slice(2);
fs.appendFileSync(process.env.TS_CI_CALLS, JSON.stringify(args) + "\\n");
if (args.includes("--list")) {
  for (let i = 0; i < Number(process.env.TS_CI_LISTED); i++) console.log("example::case_" + i + ": test");
  process.exit(Number(process.env.TS_CI_LIST_EXIT));
}
if (process.env.TS_CI_SUMMARY === "true") console.log("test result: ok. " + process.env.TS_CI_PASSED + " passed; 0 failed; " + process.env.TS_CI_IGNORED + " ignored;");
process.exit(Number(process.env.TS_CI_TEST_EXIT));
`,
    { mode: 0o755 }
  )
  try {
    const result = spawnSync('bash', [SCRIPT, profile], {
      encoding: 'utf8',
      env: {
        ...process.env,
        PATH: `${bin}${path.delimiter}${process.env.PATH}`,
        TS_CI_CALLS: calls,
        TS_CI_LISTED: String(listed),
        TS_CI_PASSED: String(passed),
        TS_CI_IGNORED: String(ignored),
        TS_CI_LIST_EXIT: String(listExit),
        TS_CI_TEST_EXIT: String(testExit),
        TS_CI_SUMMARY: String(summary),
      },
    })
    assert.ifError(result.error)
    let trace = []
    try {
      trace = readFileSync(calls, 'utf8')
        .trim()
        .split('\n')
        .filter(Boolean)
        .map(JSON.parse)
    } catch (error) {
      if (error.code !== 'ENOENT') throw error
    }
    return { ...result, trace }
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
}

test('discovers and executes the same Cargo test selection', () => {
  const result = runFixture()
  assert.equal(result.status, 0, result.stderr)
  assert.equal(result.trace.length, 2, 'should discover before execution')
  assert.deepEqual(result.trace[0].slice(-2), ['--', '--list'])
  assert.deepEqual(
    result.trace[0].slice(0, -2),
    result.trace[1],
    'should execute the discovered selection'
  )
})

test('refuses empty discovery before execution', () => {
  const result = runFixture({ listed: 0 })
  assert.equal(result.trace.length, 1, 'should stop after discovery')
  assert.notEqual(result.status, 0, 'should reject an empty selection')
  assert.match(result.stderr, /discover/i)
})

test('refuses a smaller discovered population', () => {
  const result = runFixture({ listed: 6 })
  assert.equal(
    result.trace.length,
    1,
    'should not execute an incomplete selection'
  )
  assert.notEqual(result.status, 0)
})

test('does not credit ignored-only execution', () => {
  const result = runFixture({ passed: 0, ignored: 20 })
  assert.equal(result.trace.length, 2)
  assert.notEqual(result.status, 0)
  assert.match(result.stderr, /execut/i)
})

test('requires the expected minimum to actually pass', () => {
  const result = runFixture({ passed: 6 })
  assert.notEqual(
    result.status,
    0,
    'should refuse a partial executed population'
  )
})

test('preserves discovery failures', () => {
  const result = runFixture({ listExit: 43 })
  assert.equal(result.status, 43)
  assert.equal(
    result.trace.length,
    1,
    'should not execute after a Cargo failure'
  )
})

test('preserves execution failures through output capture', () => {
  const result = runFixture({ testExit: 57 })
  assert.equal(result.status, 57)
})

test('refuses successful processes without test result evidence', () => {
  const result = runFixture({ summary: false })
  assert.notEqual(result.status, 0)
})

test('rejects unsupported lanes without invoking Cargo', () => {
  const result = runFixture({ profile: 'unknown' })
  assert.equal(result.status, 64)
  assert.deepEqual(result.trace, [])
})

test('feature-off lane selects the control excluded by an enabled policy feature', () => {
  const result = runFixture({ profile: 'core-off' })
  assert.equal(result.status, 0, result.stderr)
  assert.ok(
    result.trace[1].includes(
      'settings::auctioneer_feature_off_tests::auctioneer_config_absence_preserves_default_blobs'
    )
  )
  assert.ok(
    !result.trace[1].includes('--features'),
    'should preserve the default feature graph'
  )
})

test('Fastly lane exercises the adapter feature forwarder', () => {
  const result = runFixture({ profile: 'fastly-on' })
  assert.equal(result.status, 0, result.stderr)
  const command = result.trace[1]
  assert.equal(command[0], 'test-fastly')
  assert.equal(
    command[command.indexOf('--features') + 1],
    'trusted-server-adapter-fastly/auctioneer'
  )
})

test('reuse lane selects adapter sandbox tests', () => {
  const result = runFixture({ profile: 'reuse-on' })
  assert.equal(result.status, 0, result.stderr)
  assert.equal(result.trace[1][0], 'test-fastly-reuse')
  assert.ok(
    result.trace[1].includes('sandbox::tests::'),
    'should select tests in the adapter binary'
  )
})

test('CLI unification lanes enable the core feature without the CLI forwarder', () => {
  for (const profile of ['cli-unified', 'cli-facts-unified']) {
    const result = runFixture({ profile })
    assert.equal(result.status, 0, result.stderr)
    const command = result.trace[1]
    assert.equal(
      command[command.indexOf('--features') + 1],
      'trusted-server-core/auctioneer'
    )
  }
})
