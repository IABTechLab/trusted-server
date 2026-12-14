import assert from 'node:assert/strict'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'

import {
  assertRejectedStartup,
  launchNative,
  stopChild,
} from '../test-native-providers.mjs'

const cause =
  'startup secrets: trusted_server_secrets: missing resource or version'
const secret = 'synthetic-ec-passphrase-32-bytes-minimum-B'
const rejectedEvidence = 'invalid startup cause or secret redaction'

async function availablePort() {
  const listener = net.createServer()
  await new Promise((resolve) => listener.listen(0, '127.0.0.1', resolve))
  const port = listener.address().port
  await new Promise((resolve) => listener.close(resolve))
  return port
}

async function withLaunch(code, exercise, env = {}) {
  const app = launchNative({
    binary: process.execPath,
    args: ['-e', code],
    env,
    port: await availablePort(),
    phase: 'B',
    capture: true,
    detached: process.platform !== 'win32',
  })
  const closed = once(app.child, 'close')
  // Observe the actual producer independently of the bounded evidence capture.
  // Every controlled producer below emits less than 200 KiB.
  const stdout = []
  const stderr = []
  app.child.stdout.on('data', (chunk) => stdout.push(chunk))
  app.child.stderr.on('data', (chunk) => stderr.push(chunk))
  const observed = () => ({
    stdout: Buffer.concat(stdout),
    stderr: Buffer.concat(stderr),
  })
  try {
    await exercise(app, closed, observed)
  } finally {
    if (process.platform !== 'win32') {
      try {
        process.kill(-app.child.pid, 'SIGKILL')
      } catch (error) {
        if (error.code !== 'ESRCH') throw error
      }
    }
    await stopChild(app.child)
    await closed
  }
}

function decision(app) {
  return assertRejectedStartup(app, cause).then(
    () => true,
    (error) => {
      assert.equal(
        error.message,
        rejectedEvidence,
        'Should fail at the evidence assertion'
      )
      return false
    }
  )
}

test('actual failure launcher accepts complete short evidence from either stream', async () => {
  for (const stream of ['stdout', 'stderr']) {
    await withLaunch(
      `process.${stream}.write(${JSON.stringify(cause)}, () => process.exit(1));`,
      async (app, closed, observed) => {
        const accepted = decision(app)
        await closed
        assert(
          observed()[stream].includes(cause),
          'Producer must emit the required cause'
        )
        assert.equal(
          await accepted,
          true,
          'Complete clean evidence should pass'
        )
      }
    )
  }
})

for (const [name, tail] of [
  [
    'overflow before a trailing secret',
    `'x'.repeat(128 * 1024) + ${JSON.stringify(secret)}`,
  ],
  ['one oversized write without a secret', `'x'.repeat(128 * 1024)`],
  [
    'UTF-8 bytes beyond the cap despite fewer JavaScript characters',
    `'é'.repeat(40 * 1024)`,
  ],
]) {
  test(`actual failure launcher rejects ${name}`, async () => {
    await withLaunch(
      `process.stdout.write(${JSON.stringify(cause + '\n')} + ${tail}, () => process.exit(1));`,
      async (app, closed, observed) => {
        const accepted = decision(app)
        await closed
        assert(
          observed().stdout.length > 64 * 1024,
          'Producer must exceed the byte budget'
        )
        assert.equal(
          await accepted,
          false,
          'Overflow must not qualify a redaction claim'
        )
      }
    )
  })
}

test(
  'actual failure launcher finds a secret across chunks despite other-stream output',
  { skip: process.platform === 'win32' },
  async () => {
    const split = Math.floor(secret.length / 2)
    const code = `
    process.on('SIGUSR1', () => process.stderr.write('other-stream-noise'));
    process.on('SIGUSR2', () => process.stdout.write(${JSON.stringify(secret.slice(split))}, () => process.exit(1)));
    process.stdout.write(${JSON.stringify(cause + '\n' + secret.slice(0, split))});
    setInterval(() => {}, 1000);
  `
    await withLaunch(code, async (app, closed, observed) => {
      app.child.stdout.once('data', () => app.child.kill('SIGUSR1'))
      app.child.stderr.once('data', () => app.child.kill('SIGUSR2'))
      const accepted = decision(app)
      await closed
      assert(
        observed().stdout.includes(secret),
        'Complete secret must be present in the actual stdout producer'
      )
      assert(
        observed().stderr.includes('other-stream-noise'),
        'Other stream must intervene before the second stdout chunk'
      )
      assert.equal(
        await accepted,
        false,
        'Interleaving must not hide a split secret'
      )
    })
  }
)

test(
  'actual failure launcher cannot manufacture a cause across two streams',
  { skip: process.platform === 'win32' },
  async () => {
    const split = Math.floor(cause.length / 2)
    const code = `
    process.on('SIGUSR1', () => process.stderr.write(${JSON.stringify(cause.slice(split))}, () => process.exit(1)));
    process.stdout.write(${JSON.stringify(cause.slice(0, split))});
    setInterval(() => {}, 1000);
  `
    await withLaunch(code, async (app, closed, observed) => {
      app.child.stdout.once('data', () => app.child.kill('SIGUSR1'))
      const accepted = decision(app)
      await closed
      assert.equal(observed().stdout.toString(), cause.slice(0, split))
      assert.equal(observed().stderr.toString(), cause.slice(split))
      assert.equal(
        await accepted,
        false,
        'A cause must exist within one stream'
      )
    })
  }
)

test('actual failure launcher inspects late output before normal pipe close', async () => {
  // The values arrive through the environment, so no generated code embeds them.
  const code = `
    const writer = 'setTimeout(() => process.stdout.write(process.env.FIXTURE_SECRET, () => process.exit(0)), 250);';
    require('node:child_process').spawn(process.execPath, ['-e', writer], {stdio: 'inherit'});
    process.stdout.write(process.env.FIXTURE_CAUSE, () => process.exit(1));
  `
  const env = { FIXTURE_CAUSE: cause, FIXTURE_SECRET: secret }
  await withLaunch(code, async (app, closed, observed) => {
    const accepted = decision(app)
    await closed
    assert(
      observed().stdout.includes(secret),
      'Late writer must actually emit the secret'
    )
    assert.equal(
      await accepted,
      false,
      'Exit is not proof that piped output has finished'
    )
  }, env)
})

test(
  'actual failure launcher bounds drain when a descendant retains a pipe',
  { skip: process.platform === 'win32', timeout: 5000 },
  async () => {
    const work = await mkdtemp(
      path.join(os.tmpdir(), 'provider-output-held-pipe-')
    )
    try {
      const marker = path.join(work, 'ready')
      const holder = `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'ready'); setInterval(() => {}, 1000);`
      const code = `
      require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(holder)}], {stdio: 'inherit'});
      const timer = setInterval(() => {
        if (require('node:fs').existsSync(${JSON.stringify(marker)})) {
          clearInterval(timer);
          process.stdout.write(${JSON.stringify(cause)}, () => process.exit(1));
        }
      }, 10);
    `
      await withLaunch(code, async (app, _closed, observed) => {
        const started = performance.now()
        assert.equal(
          await decision(app),
          false,
          'Open inherited pipes cannot qualify complete evidence'
        )
        assert(
          observed().stdout.includes(cause),
          'Parent must exit after emitting the cause'
        )
        assert(
          performance.now() - started < 2500,
          'Drain rejection must remain bounded'
        )
      })
    } finally {
      await rm(work, { recursive: true, force: true })
    }
  }
)
