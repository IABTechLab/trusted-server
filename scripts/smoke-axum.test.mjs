import assert from 'node:assert/strict'
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { spawnSync } from 'node:child_process'
import test from 'node:test'

const root = resolve(import.meta.dirname, '..')

function manifestProbe(t, transform = (value) => value) {
  const directory = mkdtempSync(join(tmpdir(), 'axum-manifest-test-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const repository = join(directory, 'repository')
  const bin = join(directory, 'bin')
  mkdirSync(join(repository, 'scripts'), { recursive: true })
  mkdirSync(bin)
  for (const file of ['smoke-axum.sh', 'smoke-common.sh', 'smoke-axum-manifest.mjs']) {
    copyFileSync(join(root, 'scripts', file), join(repository, 'scripts', file))
  }
  const manifest = transform(readFileSync(join(root, 'edgezero.toml'), 'utf8'))
  writeFileSync(join(repository, 'edgezero.toml'), manifest)
  for (const adapter of ['crates/trusted-server-adapter-axum/axum.toml', 'crates/trusted-server-adapter-spin/spin.toml']) {
    mkdirSync(join(repository, adapter, '..'), { recursive: true })
    copyFileSync(join(root, adapter), join(repository, adapter))
  }
  writeFileSync(
    join(repository, 'scripts/smoke-common.sh'),
    readFileSync(join(repository, 'scripts/smoke-common.sh'), 'utf8') +
      `
smoke_start_origin() { SMOKE_ORIGIN_PID=""; }
smoke_initialize_config() { SMOKE_APP_CONFIG="$2/app.toml"; : > "$SMOKE_APP_CONFIG"; }
`
  )
  const executable = (name, source) =>
    writeFileSync(join(bin, name), source, { mode: 0o755 })
  executable(
    'ts',
    `#!${process.execPath}
const { readFileSync } = require('node:fs')
const { stringValues } = require(${JSON.stringify(join(root, 'scripts/smoke-axum-manifest.mjs'))})
const args = process.argv.slice(2)
if (args[0] !== 'config' || args[1] !== 'push') throw new Error(args.join(' '))
const values = stringValues(readFileSync(args[args.indexOf('--manifest') + 1], 'utf8'))
for (const [key, expected] of [
  ['adapters.axum.commands.serve', 'exec "$AXUM_SMOKE_BINARY"'],
  ['stores.config.default', 'trusted_server_config'],
  ['adapters.fastly.commands.serve', 'fastly compute serve -C crates/trusted-server-adapter-fastly'],
]) {
  if (values.get(key) !== expected) throw new Error(key + ': ' + values.get(key))
}
console.log('actual-smoke-rewrite-reached-publication')
process.exit(42)
`
  )
  executable('axum', '#!/bin/sh\nexit 99\n')
  return () =>
    spawnSync('/bin/bash', [join(repository, 'scripts/smoke-axum.sh')], {
      cwd: directory,
      encoding: 'utf8',
      timeout: 10000,
      env: {
        ...process.env,
        PATH: `${bin}:${process.env.PATH}`,
        TS_BIN: join(bin, 'ts'),
        AXUM_BINARY_PATH: join(bin, 'axum'),
        TMPDIR: directory,
      },
    })
}

for (const [label, transform] of [
  ['ordinary assignment', (value) => value],
  [
    'no spaces around equals',
    (value) =>
      value.replace(
        'serve = "cargo run -p trusted-server-adapter-axum"',
        'serve="cargo run -p trusted-server-adapter-axum"'
      ),
  ],
  [
    'different previous command',
    (value) =>
      value.replace(
        'serve = "cargo run -p trusted-server-adapter-axum"',
        'serve = "example-launcher --local" # fixture comment'
      ),
  ],
]) {
  test(`actual smoke rewrites only the Axum launcher: ${label}`, (t) => {
    const result = manifestProbe(t, transform)()
    assert.equal(result.status, 42, result.stderr)
    assert.match(result.stdout, /actual-smoke-rewrite-reached-publication/)
  })
}

test('actual smoke rejects a missing Axum serve key before publication', (t) => {
  const result = manifestProbe(t, (value) =>
    value.replace('serve = "cargo run -p trusted-server-adapter-axum"', '')
  )()
  assert.notEqual(result.status, 42)
  assert.match(result.stderr, /Axum serve command/)
})

for (const [label, transform] of [
  [
    'quoted target key',
    (value) =>
      value.replace(
        'serve = "cargo run -p trusted-server-adapter-axum"',
        '"serve" = "cargo run -p trusted-server-adapter-axum"'
      ),
  ],
  [
    'duplicate target key',
    (value) =>
      value.replace(
        'serve = "cargo run -p trusted-server-adapter-axum"',
        'serve = "example-one"\nserve = "example-two"'
      ),
  ],
]) {
  test(`actual smoke rejects an unsupported or ambiguous target: ${label}`, (t) => {
    const result = manifestProbe(t, transform)()
    assert.notEqual(result.status, 42)
    assert.notEqual(result.status, 0)
  })
}

function cleanupProbe(t, child, extra = '') {
  const directory = mkdtempSync(join(tmpdir(), 'axum-cleanup-test-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const source = readFileSync(join(root, 'scripts/smoke-axum.sh'), 'utf8')
  const functions = source.slice(
    source.indexOf('app_is_running() {'),
    source.indexOf('\ncleanup() {')
  )
  const program = join(directory, 'parent.cjs')
  writeFileSync(
    program,
    `const fs = require('node:fs')\nconst path = require('node:path')\nconst { spawn, spawnSync } = require('node:child_process')\nconst directory = process.argv[2]\nfs.writeFileSync(path.join(directory, 'group'), process.pid + '\\n')\n${child}\n`
  )
  return spawnSync(
    '/bin/bash',
    [
      '-euo',
      'pipefail',
      '-c',
      `
${functions}
# Job control starts the parent as the leader of its own process group.
set -m
node "$1/parent.cjs" "$1" &
APP_PID=$!
set +m
APP_PROCESS_GROUP="-$APP_PID"
APP_GROUP_FILE="$1/group"
# On any assertion failure, the test still removes its own process group.
trap 'kill -CONT "$APP_PID" 2>/dev/null || true; kill -KILL -- "-$APP_PID" 2>/dev/null || true; wait "$APP_PID" 2>/dev/null || true' EXIT
attempt=0
while [ ! -f "$1/ready" ] && [ "$attempt" -lt 100 ]; do sleep 0.01; attempt=$((attempt + 1)); done
test -f "$1/ready"
${extra}
stop_app
APP_PID=""
APP_PROCESS_GROUP=""
test ! -e "$1/spawned-after-stop"
`,
      'cleanup-test',
      directory,
    ],
    { encoding: 'utf8', timeout: 10000 }
  )
}

test('cleanup prevents a partially launched parent from spawning after its child snapshot', (t) => {
  const result = cleanupProbe(
    t,
    `fs.writeFileSync(path.join(directory, 'ready'), '')
setTimeout(() => {
  fs.writeFileSync(path.join(directory, 'spawned-after-stop'), '')
  spawnSync('sleep', ['30'])
}, 500)`,
    `
# Delay after the real snapshot. A running parent could spawn in this gap.
pgrep() {
    local snapshot
    snapshot=$(command pgrep "$@" || true)
    sleep 0.7
    printf '%s\\n' "$snapshot"
}
`
  )
  assert.equal(result.status, 0, result.stderr)
})

test('cleanup escalates an ignored server TERM while its parent can still reap', (t) => {
  const result = cleanupProbe(
    t,
    `const child = spawn(process.execPath, ['-e', "process.on('SIGTERM', () => {}); require('node:fs').writeFileSync(require('node:path').join(process.env.PROBE_DIRECTORY, 'ready'), ''); setTimeout(() => {}, 30000)"], { env: { ...process.env, PROBE_DIRECTORY: directory }, stdio: 'inherit' })
child.on('exit', () => process.exit(0))`
  )
  assert.equal(result.status, 0, result.stderr)
})

test('failed STOP confirmation resumes the owned launcher and reports failure', (t) => {
  const result = cleanupProbe(
    t,
    `fs.writeFileSync(path.join(directory, 'ready'), '')
setTimeout(() => {}, 30000)`,
    `
ps() { if [ "$1 $2" = '-o stat=' ]; then echo R; else command ps "$@"; fi; }
if stop_app; then exit 9; fi
state=$(command ps -o stat= -p "$APP_PID")
case "$state" in *T*) exit 8 ;; esac
exit 0
`
  )
  assert.equal(result.status, 0, result.stderr)
  assert.match(
    result.stderr,
    /could not confirm the owned Axum launcher stopped/
  )
})

for (const [initial, teardown, expected] of [
  [0, 7, 7],
  [42, 7, 42],
  [0, 0, 0],
]) {
  test(`EXIT cleanup preserves failure precedence: ${initial}, ${teardown}`, () => {
    const source = readFileSync(join(root, 'scripts/smoke-axum.sh'), 'utf8')
    const cleanup = source.slice(
      source.indexOf('cleanup() {'),
      source.indexOf('\ntrap cleanup')
    )
    // Cleanup finishes through the shared helper, which calls the two
    // workspace stubs below.
    const common = readFileSync(join(root, 'scripts/smoke-common.sh'), 'utf8')
    const finishStart = common.indexOf('smoke_finish_workspace() {')
    const finish = common.slice(
      finishStart,
      common.indexOf('\n}\n', finishStart) + 2
    )
    const result = spawnSync(
      '/bin/bash',
      [
        '-euo',
        'pipefail',
        '-c',
        `
${cleanup}
${finish}
stop_app() { return ${teardown}; }
smoke_stop_process() { :; }
smoke_preserve_artifacts() { :; }
smoke_remove_workspace() { :; }
ORIGIN_PID=""
WORKSPACE=""
trap cleanup EXIT
exit ${initial}
`,
      ],
      { encoding: 'utf8', timeout: 1000 }
    )
    assert.equal(result.status, expected, result.stderr)
  })
}

test('cleanup retains its verified group when the launcher exits before cleanup', (t) => {
  const result = cleanupProbe(
    t,
    `spawn('sleep', ['30'], { stdio: 'ignore' }).unref()
fs.writeFileSync(path.join(directory, 'ready'), '')`,
    'wait "$APP_PID"'
  )
  assert.equal(result.status, 0, result.stderr)
})

for (const [label, alter] of [
  ['missing', 'rm "$APP_GROUP_FILE"'],
  ['mismatched', 'printf 0 > "$APP_GROUP_FILE"'],
]) {
  test(`cleanup does not signal an unverified group receipt: ${label}`, (t) => {
    const result = cleanupProbe(
      t,
      `spawn('sleep', ['30'], { stdio: 'ignore' }).unref()
fs.writeFileSync(path.join(directory, 'ready'), '')`,
      `
wait "$APP_PID"
${alter}
if stop_app; then exit 9; fi
kill -0 -- "$APP_PROCESS_GROUP"
exit 0
`
    )
    assert.equal(result.status, 0, result.stderr)
    assert.match(
      result.stderr,
      /Axum did not exit within the teardown deadline/
    )
  })
}

test('cleanup reads a receipt published after it begins but before the launcher exits', (t) => {
  const result = cleanupProbe(
    t,
    `fs.writeFileSync(path.join(directory, 'ready'), '')
setTimeout(() => {
  // The job-control parent leads its own process group.
  fs.writeFileSync(path.join(directory, 'group'), String(process.pid))
  spawn('sleep', ['30'], { stdio: 'ignore' }).unref()
}, 300)`,
    `
rm "$APP_GROUP_FILE"
kill() {
    if [ "$1" = -STOP ]; then sleep 0.6; fi
    builtin kill "$@"
}
`
  )
  assert.equal(result.status, 0, result.stderr)
})
