const assert = require('node:assert/strict')
const { readFileSync } = require('node:fs')
const { join } = require('node:path')
const { test } = require('node:test')
const { chromium } = require('playwright')

const origin = 'https://publisher.example.com'
const dist = join(__dirname, '../../trusted-server-js/dist')
const manifest = JSON.parse(
  readFileSync(join(dist, 'prebid/manifest.json'), 'utf8')
)
const combined = readFileSync(join(dist, 'prebid', manifest.filename), 'utf8')
const core = readFileSync(join(dist, 'tsjs-core.js'), 'utf8')

const setup = `
window.pbjs = {que: [], cmd: [], yield: false};
window.__tsjs_prebid = { rehostProtocolVersion: ${Number(manifest.rehostProtocolVersion)},
  serverSideBidders: ['example-owned'], clientSideBidders: ['example-native'] };
window.results = {ready: [], auctions: [], gamRefreshes: []};
window.__beforePublisherQueue = () => {
  for (const code of ['example-owned', 'example-native']) {
    pbjs.registerBidAdapter(undefined, code, {
      code, supportedMediaTypes: ['banner'], isBidRequestValid() { return true; },
      buildRequests() { return {method: 'GET', url: '${origin}/bid/' + code}; },
      interpretResponse() { return []; },
    });
  }
};
window.startAuction = () => {
  results.ready.push(window.__tsjsPrebidShimInstalled === true);
  pbjs.requestBids({adUnitCodes: ['example-slot'], bidsBackHandler(bids, timedOut) {
    results.auctions.push({timedOut, bidders: (bids['example-slot']?.bids ?? []).map(bid => bid.bidderCode)});
  }});
};
// GPT loads after the combined script. It drains the queue the publisher
// bootstrapped and replaces it with an immediate one, as real GPT does.
window.loadGpt = () => {
  const slot = {
    getSlotElementId: () => 'example-slot', getAdUnitPath: () => '/123/example',
    getSizes: () => [[300, 250]], getTargeting: () => [],
    setTargeting() { return slot; }, clearTargeting() { return slot; },
  };
  const pubads = {
    getSlots: () => [slot],
    refresh(slots) { results.gamRefreshes.push((slots ?? [slot]).map(s => s.getSlotElementId())); },
  };
  googletag.pubads = () => pubads;
  const queued = googletag.cmd;
  googletag.cmd = {push(fn) { fn(); }};
  queued.forEach(fn => fn());
};
pbjs.que.push(() => {
  // The installer ran first in this queue, before the publisher's GPT bootstrap.
  window.googletag = window.googletag || {cmd: []};
  googletag.cmd = googletag.cmd || [];
  pbjs.setConfig({userSync: {syncEnabled: false, auctionDelay: 143}});
  pbjs.addAdUnits([{code: 'example-slot', mediaTypes: {banner: {sizes: [[300, 250]]}}, bids: [
    {bidder: 'example-owned', params: {placement: 'example-placement'}},
    {bidder: 'example-native', params: {}},
  ]}]);
  startAuction();
});
`

function html() {
  return `<!doctype html><script src="/core.js"></script><script>${setup}</script>
<script defer src="/combined.js" integrity="${manifest.sri}" onerror="window.bundleBlocked = true"></script>`
}

test('the packaged script routes queued and GPT refresh auctions and refuses changed bytes', async () => {
  const browser = await chromium.launch({ headless: true })
  try {
    for (const tampered of [false, true]) {
      const context = await browser.newContext({ serviceWorkers: 'block' })
      try {
        const native = []
        const server = []
        await context.route('**/*', (route) => {
          const request = route.request()
          const url = new URL(request.url())
          if (url.origin !== origin) return route.abort()
          if (url.pathname === '/')
            return route.fulfill({ contentType: 'text/html', body: html() })
          if (url.pathname === '/core.js')
            return route.fulfill({
              contentType: 'application/javascript',
              body: core,
            })
          if (url.pathname === '/combined.js') {
            return route.fulfill({
              contentType: 'application/javascript',
              body: tampered ? combined + '\n// changed\n' : combined,
            })
          }
          if (url.pathname === '/auction') {
            server.push(request.postDataJSON())
            return route.fulfill({
              json: {
                seatbid: [
                  {
                    seat: 'example-owned',
                    bid: [
                      {
                        impid: 'example-slot',
                        price: 1.25,
                        w: 300,
                        h: 250,
                        crid: 'example-creative',
                        adm: '<p>Example bid</p>',
                      },
                    ],
                  },
                ],
              },
            })
          }
          if (url.pathname.startsWith('/bid/')) {
            native.push(url.pathname.slice('/bid/'.length))
            return route.fulfill({ json: {} })
          }
          return route.abort()
        })
        const page = await context.newPage()
        await page.goto(origin, { waitUntil: 'load' })
        if (tampered) {
          assert.equal(await page.evaluate(() => window.bundleBlocked), true)
          assert.deepEqual(server, [])
          assert.deepEqual(native, [])
          continue
        }
        await page.waitForFunction(() => window.results.auctions.length === 1)
        await page.evaluate(() => window.startAuction())
        await page.waitForFunction(() => window.results.auctions.length === 2)
        assert.deepEqual(await page.evaluate(() => window.results), {
          ready: [true, true],
          auctions: Array.from({ length: 2 }, () => ({
            timedOut: false,
            bidders: ['example-owned'],
          })),
          gamRefreshes: [],
        })
        // GPT bootstrapped inside the first publisher queue callback still
        // routes a later publisher refresh through the Trusted Server auction.
        await page.evaluate(() => {
          window.loadGpt()
          window.googletag.pubads().refresh()
        })
        await page.waitForFunction(
          () => window.results.gamRefreshes.length === 1
        )
        assert.deepEqual(await page.evaluate(() => window.results.gamRefreshes), [
          ['example-slot'],
        ])
        assert.deepEqual(native, [
          'example-native',
          'example-native',
          'example-native',
        ])
        assert.equal(server.length, 3)
        for (const {
          adUnits: [adUnit],
        } of server) {
          assert.equal(adUnit.code, 'example-slot')
          assert.deepEqual(adUnit.bids[0].params.bidderParams, {
            'example-owned': { placement: 'example-placement' },
          })
        }
        assert.equal(
          await page.evaluate(() =>
            window.pbjs.getConfig('userSync.auctionDelay')
          ),
          143
        )
      } finally {
        await context.close()
      }
    }
  } finally {
    await browser.close()
  }
})
