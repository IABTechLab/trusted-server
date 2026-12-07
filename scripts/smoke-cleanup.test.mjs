import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { test } from 'node:test'

const library = path.resolve('scripts/smoke-common.sh')
const shells = ['/bin/bash', '/opt/homebrew/bin/bash'].filter(existsSync)
for (const shell of shells) {
  for (const initial of [0, 42]) {
    for (const populated of [false, true]) {
      test(`${shell}: retention failure still removes ${populated ? 'populated' : 'empty'} workspace and preserves status ${initial}`, () => {
        const root = mkdtempSync(path.join(tmpdir(), 'smoke-cleanup-test-'))
        try {
          const workspace = path.join(root, 'trusted-server-smoke-test.owned')
          mkdirSync(workspace)
          if (populated)
            writeFileSync(
              path.join(workspace, 'fixture.log'),
              'synthetic diagnostic'
            )
          const destination = path.join(root, 'file')
          writeFileSync(destination, 'not a directory')
          const script = `set -euo pipefail
. "$LIBRARY"
cleanup() {
  local status=$?
  smoke_finish_workspace "$WORKSPACE" "$status"
}
trap cleanup EXIT
exit "$INITIAL_STATUS"
`
          const result = spawnSync(shell, ['-c', script], {
            env: {
              ...process.env,
              TMPDIR: root,
              LIBRARY: library,
              WORKSPACE: workspace,
              SMOKE_ARTIFACT_DIR: destination,
              INITIAL_STATUS: String(initial),
            },
            encoding: 'utf8',
            timeout: 10000,
          })
          assert.equal(result.error, undefined)
          assert.equal(existsSync(workspace), false, result.stderr)
          assert.equal(result.status, initial || 1, result.stderr)
          assert.match(result.stderr, /artifact retention failed/)
        } finally {
          rmSync(root, { recursive: true, force: true })
        }
      })
    }
  }
  test(`${shell}: successful retention copies only captures and removes workspace`, () => {
    const root = mkdtempSync(path.join(tmpdir(), 'smoke-cleanup-test-'))
    try {
      const workspace = path.join(root, 'trusted-server-smoke-test.owned')
      mkdirSync(workspace)
      writeFileSync(path.join(workspace, 'fixture.log'), 'synthetic diagnostic')
      writeFileSync(
        path.join(workspace, 'config.toml'),
        'fictional-private-value'
      )
      const destination = path.join(root, 'artifacts')
      const result = spawnSync(
        shell,
        [
          '-c',
          'set -euo pipefail; . "$LIBRARY"; smoke_finish_workspace "$WORKSPACE" 0',
        ],
        {
          env: {
            ...process.env,
            TMPDIR: root,
            LIBRARY: library,
            WORKSPACE: workspace,
            SMOKE_ARTIFACT_DIR: destination,
          },
          encoding: 'utf8',
          timeout: 10000,
        }
      )
      assert.equal(result.status, 0, result.stderr)
      assert.equal(existsSync(workspace), false)
      assert.equal(
        readFileSync(path.join(destination, 'fixture.log'), 'utf8'),
        'synthetic diagnostic'
      )
      assert.equal(existsSync(path.join(destination, 'config.toml')), false)
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })
}
