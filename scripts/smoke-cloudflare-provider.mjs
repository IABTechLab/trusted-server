// Local pull-sync partner. Withhold the UID until the smoke client has read
// the replayed publisher response, so the follow-up cannot write inline.
import { readFileSync } from 'node:fs'
import { createServer } from 'node:https'

const [certificate, key] = process.argv.slice(2)
const token = process.env.SMOKE_PULL_TOKEN
const waiting = new Map()
const server = createServer(
  { cert: readFileSync(certificate), key: readFileSync(key) },
  (request, response) => {
    const { pathname, searchParams } = new URL(request.url, 'https://127.0.0.1')
    const ec = searchParams.get('ec_id')
    if (request.headers.authorization !== `Bearer ${token}` || !ec) {
      response.writeHead(400).end()
      return
    }
    if (request.method === 'GET' && pathname === '/lookup' && !waiting.has(ec)) {
      waiting.set(ec, response)
      response.once('close', () => waiting.delete(ec))
    } else if (request.method === 'POST' && pathname === '/release' && waiting.has(ec)) {
      waiting.get(ec).writeHead(200, { 'content-type': 'application/json' })
        .end(JSON.stringify({ uid: 'smoke-pull-sync-uid' }))
      response.writeHead(204).end()
    } else {
      response.writeHead(404).end()
    }
  }
)
server.listen(0, '127.0.0.1', () => {
  console.log(`https://127.0.0.1:${server.address().port}`)
})
