import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import {
  access,
  chmod,
  mkdir,
  mkdtemp,
  readdir,
  rm,
  writeFile,
} from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import { test } from 'node:test'

import { dockerEnvironment } from '../test-native-providers.mjs'

const execute = promisify(execFile)
const entry = fileURLToPath(
  new URL('../test-native-providers.mjs', import.meta.url)
)
const rejected = [
  'ssh://fixture-token@remote.example.com',
  'tcp://remote.example.com:2376',
  'http://remote.example.com',
  'npipe:////./pipe/docker_engine',
  'unix://authority.example.com/socket',
  'unix:///tmp/example.sock?token=fixture-token',
  'unix:///tmp/example.sock#fixture-token',
  'unix:///tmp/../example.sock',
  ' unix:///tmp/example.sock',
  'unix:///',
]

async function exists(file) {
  try {
    await access(file)
    return true
  } catch (error) {
    if (error.code === 'ENOENT') return false
    throw error
  }
}

async function invoke(host, inspect) {
  const work = await mkdtemp(path.join(os.tmpdir(), 'native-docker-preflight-'))
  try {
    const bin = path.join(work, 'bin')
    const temporary = path.join(work, 'temporary')
    const marker = path.join(work, 'docker-invoked')
    await mkdir(bin)
    await mkdir(temporary)
    const docker = path.join(bin, 'docker')
    await writeFile(
      docker,
      `#!${process.execPath}
require('node:fs').appendFileSync(${JSON.stringify(marker)}, 'invoked\\n');
process.exit(1);
`
    )
    await chmod(docker, 0o700)
    // No real Docker executable can be reached through this isolated PATH.
    const env = { PATH: bin, TMPDIR: temporary }
    if (host !== undefined) env.DOCKER_HOST = host
    let result
    try {
      await execute(process.execPath, [entry, process.execPath], {
        env,
        timeout: 5000,
      })
      assert.fail(
        'The controlled invocation must fail rather than launch providers'
      )
    } catch (error) {
      assert.equal(
        error.code,
        1,
        'Should receive a controlled CLI failure, not a timeout/setup error'
      )
      result = error
    }
    await inspect({ marker, temporary, output: result.stdout + result.stderr })
  } finally {
    await rm(work, { recursive: true, force: true })
  }
}

test('Docker environment rejects unsupported endpoint values without echoing them', () => {
  for (const endpoint of rejected) {
    assert.throws(
      () => dockerEnvironment('/tmp/fixture', { DOCKER_HOST: endpoint }),
      {
        message: 'unsupported Docker endpoint',
      }
    )
  }
})

test('actual CLI preflight rejects remote topology before Docker or workspace allocation', async () => {
  for (const endpoint of rejected.slice(0, 3)) {
    await invoke(endpoint, async ({ marker, temporary, output }) => {
      assert.equal(
        await exists(marker),
        false,
        'Unsupported endpoints must be rejected before any Docker command'
      )
      assert.deepEqual(
        await readdir(temporary),
        [],
        'Preflight rejection must not allocate a fixture workspace'
      )
      assert(
        !output.includes(endpoint),
        'Endpoint bytes must not appear in diagnostics'
      )
      assert(
        !output.includes('fixture-token'),
        'Endpoint credentials must not appear in diagnostics'
      )
    })
  }
})

test('actual CLI keeps default and explicit local Unix-socket selections', async () => {
  for (const endpoint of [undefined, '', 'unix:///tmp/example-docker.sock']) {
    await invoke(endpoint, async ({ marker, temporary }) => {
      assert.equal(
        await exists(marker),
        true,
        'Supported local selection must reach the controlled Docker executable'
      )
      assert.deepEqual(
        await readdir(temporary),
        [],
        'A controlled Docker failure must remove the owned workspace'
      )
    })
  }
})
