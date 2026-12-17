import assert from 'node:assert/strict'
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import test from 'node:test'

const repositoryRoot = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '..'
)
const guardPath = path.join(repositoryRoot, 'scripts/check-ci-concurrency.sh')
const firstAttempt =
  "github.event_name == 'pull_request' && github.run_attempt == 1"
const workflowGroup =
  '$' +
  '{{ github.workflow }}-' +
  '$' +
  '{{ ' +
  firstAttempt +
  " && format('pr-{0}', github.event.pull_request.number) || format('run-{0}', github.run_id) }}"
const cancelExpression = '$' + '{{ ' + firstAttempt + ' }}'

function workflow(job, options = {}) {
  const lines = [
    'name: ' + job,
    'on:',
    '  pull_request:',
    'concurrency:',
    '  group: ' + (options.group ?? workflowGroup),
    '  cancel-in-progress: ' + (options.cancel ?? cancelExpression),
    'jobs:',
    '  ' + job + ':',
    '    runs-on: ubuntu-latest',
  ]
  if (options.timeout !== false) {
    lines.push('    timeout-minutes: ' + (options.timeout ?? 5))
  }
  lines.push('    steps:', '      - run: echo test')
  return lines.join('\n') + '\n'
}

function fixtureRoot() {
  const root = mkdtempSync(path.join(os.tmpdir(), 'check-ci-concurrency-'))
  const workflowsPath = path.join(root, '.github/workflows')
  mkdirSync(workflowsPath, { recursive: true })
  writeFileSync(path.join(workflowsPath, 'test.yml'), workflow('test-rust'))
  writeFileSync(path.join(workflowsPath, 'format.yml'), workflow('format-rust'))
  writeFileSync(
    path.join(workflowsPath, 'push-only.yml'),
    [
      'name: Push only',
      'on:',
      '  push:',
      'jobs:',
      '  build:',
      '    runs-on: ubuntu-latest',
      '    steps:',
      '      - run: echo test',
      '',
    ].join('\n')
  )
  writeFileSync(
    path.join(workflowsPath, 'reusable.yml'),
    [
      'name: Reusable caller',
      'on:',
      '  pull_request:',
      'concurrency:',
      '  group: ' + workflowGroup,
      '  cancel-in-progress: ' + cancelExpression,
      'jobs:',
      '  call:',
      '    uses: example/reusable/.github/workflows/test.yml@main',
      '',
    ].join('\n')
  )
  return { root, formatPath: path.join(workflowsPath, 'format.yml') }
}

function runGuard(root) {
  return spawnSync('bash', [guardPath, '--root', root], { encoding: 'utf8' })
}

function withFixture(callback) {
  const fixture = fixtureRoot()
  try {
    callback(fixture)
  } finally {
    rmSync(fixture.root, { recursive: true, force: true })
  }
}

function assertAccepted(root) {
  const result = runGuard(root)
  assert.equal(
    result.error,
    undefined,
    'should start the guard: ' + result.error
  )
  assert.equal(result.status, 0, result.stdout + '\n' + result.stderr)
}

function assertRejected(root, expectedMessage) {
  const result = runGuard(root)
  assert.equal(
    result.error,
    undefined,
    'should start the guard: ' + result.error
  )
  assert.notEqual(
    result.status,
    0,
    'should reject the policy:\n' + result.stdout + '\n' + result.stderr
  )
  assert.match(result.stdout + result.stderr, expectedMessage)
}

test('accepts the first-attempt per-PR block and job timeouts', () => {
  withFixture(({ root }) => assertAccepted(root))
})

test('rejects a group without the run_attempt check', () => {
  withFixture(({ root, formatPath }) => {
    writeFileSync(
      formatPath,
      workflow('format-rust', {
        group: workflowGroup.replace(' && github.run_attempt == 1', ''),
      })
    )
    assertRejected(root, /workflow concurrency/)
  })
})

test('rejects the earlier number-or-run-ID group', () => {
  withFixture(({ root, formatPath }) => {
    writeFileSync(
      formatPath,
      workflow('format-rust', {
        group:
          '$' +
          '{{ github.workflow }}-' +
          '$' +
          '{{ github.event.pull_request.number || github.run_id }}',
      })
    )
    assertRejected(root, /workflow concurrency/)
  })
})

test('rejects a constant cancel-in-progress', () => {
  withFixture(({ root, formatPath }) => {
    writeFileSync(formatPath, workflow('format-rust', { cancel: 'true' }))
    assertRejected(root, /workflow concurrency/)
    writeFileSync(formatPath, workflow('format-rust', { cancel: 'false' }))
    assertRejected(root, /workflow concurrency/)
  })
})

test('rejects a PR workflow without a concurrency block', () => {
  withFixture(({ root, formatPath }) => {
    const source = workflow('format-rust')
    writeFileSync(
      formatPath,
      source.replace(
        'concurrency:\n  group: ' +
          workflowGroup +
          '\n  cancel-in-progress: ' +
          cancelExpression +
          '\n',
        ''
      )
    )
    assertRejected(root, /workflow concurrency/)
  })
})

test('requires every non-reusable PR job to set a timeout', () => {
  withFixture(({ root, formatPath }) => {
    writeFileSync(formatPath, workflow('format-rust', { timeout: false }))
    assertRejected(root, /timeout-minutes/)
  })
})

test('rejects a PR workflow that yq cannot parse', () => {
  withFixture(({ root, formatPath }) => {
    writeFileSync(
      formatPath,
      workflow('format-rust').replace(
        'runs-on: ubuntu-latest',
        'runs-on: [ubuntu-latest'
      )
    )
    assertRejected(root, /could not read/)
  })
})

test('checks workflows with string and list pull_request triggers', () => {
  withFixture(({ root, formatPath }) => {
    const source = workflow('format-rust', { timeout: false })
    writeFileSync(
      formatPath,
      source.replace('on:\n  pull_request:', 'on: pull_request')
    )
    assertRejected(root, /timeout-minutes/)
    writeFileSync(
      formatPath,
      source.replace('on:\n  pull_request:', 'on: [push, pull_request]')
    )
    assertRejected(root, /timeout-minutes/)
  })
})

test('accepts expression timeouts and rejects a zero timeout', () => {
  withFixture(({ root, formatPath }) => {
    writeFileSync(
      formatPath,
      workflow('format-rust', {
        timeout: '$' + "{{ matrix.os == 'windows-latest' && 65 || 30 }}",
      })
    )
    assertAccepted(root)
    writeFileSync(formatPath, workflow('format-rust', { timeout: 0 }))
    assertRejected(root, /timeout-minutes/)
  })
})
