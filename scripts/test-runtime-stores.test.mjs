// This launcher double tests process cleanup only, not runtime/store behavior.
import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import {
  chmod,
  mkdtemp,
  readFile,
  readdir,
  rm,
  writeFile,
} from 'node:fs/promises'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import test from 'node:test'

const execute = promisify(execFile)
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')

function connects(port) {
  return new Promise((resolve) => {
    const socket = net.createConnection({ host: '127.0.0.1', port })
    const done = (result) => {
      socket.destroy()
      resolve(result)
    }
    socket.setTimeout(100)
    socket.once('connect', () => done(true))
    socket.once('error', () => done(false))
    socket.once('timeout', () => done(false))
  })
}

test(
  'cleanup kills an owned descendant after its launcher exits',
  { skip: process.platform === 'win32' },
  async () => {
    const workspace = await mkdtemp(
      path.join(os.tmpdir(), 'runtime-store-cleanup-')
    )
    const marker = path.join(workspace, 'descendant.json')
    let descendant
    try {
      const worker = `
      const http = require('node:http');
      const fs = require('node:fs');
      const [port, marker] = process.argv.slice(1);
      const state = {pid: process.pid, group: process.ppid, port: Number(port), requests: 0, ignoredTerm: false};
      const record = () => fs.writeFileSync(marker, JSON.stringify(state));
      process.on('SIGTERM', () => {state.ignoredTerm = true; record();});
      http.createServer((request, response) => {
        state.requests++; record();
        setTimeout(() => response.end('fixture-kid'), 110);
      }).listen(Number(port), '127.0.0.1', record);
    `
      const launcher = path.join(workspace, 'fake-spin')
      await writeFile(
        launcher,
        `#!/usr/bin/env node
const {spawn} = require('node:child_process');
const port = process.argv[process.argv.indexOf('--listen') + 1].split(':').at(-1);
spawn(process.execPath, ['-e', ${JSON.stringify(worker)}, port, ${JSON.stringify(marker)}], {stdio: 'ignore'});
process.on('SIGTERM', () => setTimeout(() => process.exit(0), 100));
`
      )
      await chmod(launcher, 0o700)
      await execute(
        process.execPath,
        [
          path.join(root, 'scripts/test-runtime-stores.mjs'),
          'spin',
          '--runtime',
          launcher,
          '--only-bridge',
          '--artifact',
          path.join(workspace, 'unused.wasm'),
        ],
        {
          cwd: workspace,
          env: {
            ...process.env,
            PATH: `${path.dirname(process.execPath)}:${process.env.PATH}`,
          },
          timeout: 10000,
        }
      )
      descendant = JSON.parse(await readFile(marker, 'utf8'))
      assert.equal(
        descendant.requests,
        2,
        'Cleanup control must pass both fixture requests'
      )
      assert.equal(
        descendant.ignoredTerm,
        true,
        'Descendant must actually ignore the group TERM signal'
      )
      for (
        let attempt = 0;
        attempt < 20 && (await connects(descendant.port));
        attempt++
      )
        await delay(25)
      assert.equal(
        await connects(descendant.port),
        false,
        'Cleanup must kill the descendant even after the launcher exits'
      )
    } finally {
      if (!descendant) {
        try {
          descendant = JSON.parse(await readFile(marker, 'utf8'))
        } catch {}
      }
      if (descendant?.group) {
        try {
          process.kill(-descendant.group, 'SIGKILL')
        } catch (error) {
          if (error.code !== 'ESRCH') throw error
        }
      }
      await rm(workspace, { recursive: true, force: true })
    }
  }
)

test(
  'cleanup removes the private workspace even when signalling fails',
  {
    skip: process.platform === 'win32',
  },
  async () => {
    const workspace = await mkdtemp(
      path.join(os.tmpdir(), 'runtime-store-error-')
    )
    try {
      const preload = path.join(workspace, 'deny.cjs')
      await writeFile(
        preload,
        `
      process.kill = () => {
        throw Object.assign(new Error('denied signal'), {code: 'EPERM'})
      }
    `
      )
      await assert.rejects(
        execute(
          process.execPath,
          [
            '--require',
            preload,
            path.join(root, 'scripts/test-runtime-stores.mjs'),
            'spin',
            '--runtime',
            '/usr/bin/false',
            '--only-bridge',
          ],
          {
            env: { ...process.env, TMPDIR: workspace },
            timeout: 10000,
          }
        ),
        /denied signal/
      )
      assert.deepEqual(await readdir(workspace), ['deny.cjs'])
    } finally {
      await rm(workspace, { recursive: true, force: true })
    }
  }
)
