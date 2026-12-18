const assert = require('node:assert/strict')
const fs = require('node:fs')
const http = require('node:http')
const os = require('node:os')
const path = require('node:path')
const { test } = require('node:test')
const vm = require('node:vm')
const typescript = require('../../trusted-server-js/lib/node_modules/typescript')

function load(filename, modules = {}) {
  const source = typescript.transpileModule(
    fs.readFileSync(path.join(__dirname, filename), 'utf8'),
    {
      compilerOptions: {
        module: typescript.ModuleKind.CommonJS,
        target: typescript.ScriptTarget.ES2022,
      },
    }
  ).outputText
  const module = { exports: {} }
  vm.runInNewContext(source, {
    module,
    exports: module.exports,
    __dirname: path.join(__dirname, path.dirname(filename)),
    process,
    console,
    fetch,
    setTimeout,
    require: (name) => modules[name] || require(name),
  })
  return module.exports
}

async function fixture(run) {
  const requests = []
  let status = 200
  const server = http.createServer((request, response) => {
    requests.push(request.url)
    if (request.url === '/landing') response.writeHead(200).end('ready')
    else response.writeHead(status, { Location: '/landing' }).end()
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const port = server.address().port
  try {
    await run({
      port,
      requests,
      setStatus(value) {
        status = value
      },
    })
  } finally {
    server.closeAllConnections()
    await new Promise((resolve) => server.close(resolve))
  }
}

test('application readiness requires direct 200; origin readiness accepts redirects and successful statuses', async () => {
  const helpers = load('helpers/wait-for-ready.ts')
  const options = { maxAttempts: 1, intervalMs: 0 }
  await fixture(async ({ port, requests, setStatus }) => {
    const base = `http://127.0.0.1:${port}`
    await helpers.waitForReady(base, options)
    assert.deepEqual(requests.splice(0), ['/ready'])
    setStatus(302)
    await assert.rejects(helpers.waitForReady(base, options), /not ready/)
    assert.deepEqual(requests.splice(0), ['/ready'])
    await helpers.waitForOrigin(base, '/', options)
    assert.deepEqual(requests.splice(0), ['/', '/landing'])
    setStatus(204)
    await assert.rejects(helpers.waitForReady(base, options), /not ready/)
    await helpers.waitForOrigin(base, '/', options)
  })
})

test(
  'actual startContainer follows the origin redirect using the selected container port',
  { timeout: 25000 },
  async () => {
    const directory = fs.mkdtempSync(
      path.join(os.tmpdir(), 'readiness-container-')
    )
    const savedPath = process.env.PATH
    const savedPort = process.env.INTEGRATION_ORIGIN_PORT
    const argsFile = path.join(directory, 'docker-args')
    try {
      fs.writeFileSync(
        path.join(directory, 'docker'),
        `#!/bin/sh\nprintf '%s\\n' "$@" > '${argsFile}'\nprintf '%s\\n' fictional-container-id\n`,
        { mode: 0o700 }
      )
      process.env.PATH = `${directory}${path.delimiter}${savedPath}`
      await fixture(async ({ port, requests, setStatus }) => {
        process.env.INTEGRATION_ORIGIN_PORT = String(port)
        setStatus(302)
        const helpers = load('helpers/wait-for-ready.ts')
        const infra = load('helpers/infra.ts', {
          './wait-for-ready.js': helpers,
        })
        assert.equal(
          await infra.startContainer('nextjs'),
          'fictional-container-id'
        )
        assert.deepEqual(requests, ['/', '/landing'])
        const args = fs.readFileSync(argsFile, 'utf8').trim().split('\n')
        assert.deepEqual(args.slice(0, 5), [
          'run',
          '-d',
          '--rm',
          '-p',
          `${port}:3000`,
        ])
        assert.ok(args.includes(`ORIGIN_HOST=127.0.0.1:${port}`))
      })
    } finally {
      process.env.PATH = savedPath
      if (savedPort === undefined) delete process.env.INTEGRATION_ORIGIN_PORT
      else process.env.INTEGRATION_ORIGIN_PORT = savedPort
      fs.rmSync(directory, { recursive: true, force: true })
    }
  }
)
