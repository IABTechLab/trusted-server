import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { test } from 'node:test'

const repository = process.cwd()
const pins = Object.fromEntries(
  readFileSync('.tool-versions', 'utf8')
    .trim()
    .split('\n')
    .map((line) => line.trim().split(/\s+/))
)
async function port() {
  const server = createServer()
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const result = server.address().port
  await new Promise((resolve) => server.close(resolve))
  return result
}
function executable(filename, source) {
  writeFileSync(filename, `#!/bin/sh\n${source}\n`, { mode: 0o700 })
}
async function run(
  adapter,
  shell,
  relativeBundle = false,
  missing = false,
  inspectBundle = false
) {
  const root = mkdtempSync(path.join(tmpdir(), 'smoke-runner-test-'))
  const originPort = await port()
  let ownedProcessGroup
  try {
    const tools = path.join(root, 'tools')
    mkdirSync(tools)
    for (const name of ['fastly', 'viceroy', 'cargo'])
      executable(path.join(tools, name), 'exit 0')
    executable(path.join(tools, 'wrangler'), `echo '${pins.wrangler}'`)
    executable(path.join(tools, 'spin'), `echo 'spin ${pins.spin}'`)
    const bundle = path.join(root, '-bundle with spaces')
    mkdirSync(bundle)
    writeFileSync(path.join(bundle, 'index.js'), 'synthetic-bundle-marker')
    const witness = path.join(root, 'witness')
    const cli = path.join(tools, 'ts')
    executable(
      cli,
      inspectBundle
        ? `
# Like the real command, init writes the template's Fastly storage block.
if [ "$1 $2 $3" = 'config init --app-config' ]; then
  printf '[ec.storage]\\nstore = "trusted_server_kv"\\n' > "$4"
  exit 0
fi
if [ "$1 $2" = 'config push' ]; then
  case "$(readlink "$PWD/crates/trusted-server-adapter-cloudflare/build")" in /*) ;; *) exit 43 ;; esac
  grep -q synthetic-bundle-marker "$PWD/crates/trusted-server-adapter-cloudflare/build/index.js" || exit 44
  printf witnessed > "$WITNESS"
  exit 42
fi
exit 0`
        : 'exit 42'
    )
    const artifactFile = path.join(root, 'artifact-file')
    writeFileSync(artifactFile, 'not a directory')
    const selected = missing
      ? 'missing-relative-bundle'
      : relativeBundle
        ? path.relative(root, bundle)
        : bundle
    const result = spawnSync(
      shell,
      [path.join(repository, `scripts/smoke-${adapter}.sh`)],
      {
        cwd: root,
        env: {
          ...process.env,
          PATH: `${tools}${path.delimiter}${process.env.PATH}`,
          TMPDIR: root,
          TS_BIN: cli,
          WITNESS: witness,
          AXUM_BINARY_PATH: cli,
          WASM_BINARY_PATH: cli,
          SPIN_WASM_PATH: cli,
          VICEROY_BINARY_PATH: path.join(tools, 'viceroy'),
          CLOUDFLARE_BUILD_PATH: selected,
          [`${adapter.toUpperCase()}_SMOKE_ORIGIN_PORT`]: String(originPort),
          SMOKE_ARTIFACT_DIR: artifactFile,
        },
        encoding: 'utf8',
        detached: true,
        timeout: 30000,
      }
    )
    ownedProcessGroup = result.pid
    assert.equal(result.error, undefined)
    if (missing) {
      assert.equal(result.status, 1, result.stderr)
      assert.ok(
        result.stderr.includes('missing-relative-bundle/index.js'),
        result.stderr
      )
    } else {
      assert.equal(result.status, 42, result.stderr)
      if (inspectBundle)
        assert.equal(readFileSync(witness, 'utf8'), 'witnessed')
    }
    assert.match(result.stderr, /artifact retention failed/)
    assert.equal(
      readdirSync(root).some((name) =>
        name.startsWith('trusted-server-smoke-')
      ),
      false,
      result.stderr
    )
    const listener = createServer()
    await new Promise((resolve, reject) => {
      listener.once('error', reject)
      listener.listen(originPort, '127.0.0.1', resolve)
    })
    await new Promise((resolve) => listener.close(resolve))
  } finally {
    if (ownedProcessGroup) {
      try {
        process.kill(-ownedProcessGroup, 'SIGKILL')
      } catch (error) {
        if (error.code !== 'ESRCH') throw error
      }
    }
    rmSync(root, { recursive: true, force: true })
  }
}
for (const shell of ['/bin/bash', '/opt/homebrew/bin/bash'].filter(
  existsSync
)) {
  for (const adapter of ['axum', 'fastly', 'cloudflare', 'spin']) {
    test(`${shell}: actual ${adapter} trap preserves failure and releases workspace and origin`, () =>
      run(adapter, shell))
  }
  for (const relative of [false, true]) {
    test(`${shell}: Cloudflare actual config-push caller sees ${relative ? 'relative' : 'absolute'} selected bundle`, () =>
      run('cloudflare', shell, relative, false, true))
  }
  test(`${shell}: missing Cloudflare override reports selected path`, () =>
    run('cloudflare', shell, true, true))
}
