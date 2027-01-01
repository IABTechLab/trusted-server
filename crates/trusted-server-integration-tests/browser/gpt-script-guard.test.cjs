const assert = require('node:assert/strict')
const { join } = require('node:path')
const { test } = require('node:test')
const { chromium } = require('playwright')

test('GPT writes preserve publisher scripts and table cells under Trusted Types', async (t) => {
  const browser = await chromium.launch()
  t.after(() => browser.close())
  const page = await browser.newPage()
  const origin = 'https://publisher.example.com'
  const src = 'https://securepubads.g.doubleclick.net/tag/js/gpt.js'.replace('.', '&#46;')
  const body = `<!doctype html>
    <script>
      window.__tsjs_gpt_enabled = true;
      window.sinks = [];
      trustedTypes.createPolicy('default', {
        createHTML(value, type, sink) {
          sinks.push(sink);
          if (sink === 'DOMParser parseFromString') throw new TypeError('parser rejected');
          return value;
        }
      });
    </script>
    <script src="/bundle.js"></script>
    <body><table><tr><script>
      document.write('<script>window.inlineRan = true;<\\/script>');
      document.writeln('<td>publisher</td><script src="${src}?x=1&amp;y=3"><\\/script>');
    </script></tr></table>`

  await page.route('**/*', (route) => {
    switch (route.request().url()) {
      case origin + '/':
        return route.fulfill({
          contentType: 'text/html',
          headers: { 'Content-Security-Policy': "require-trusted-types-for 'script'" },
          body,
        })
      case origin + '/bundle.js':
        return route.fulfill({
          // Match serve_tsjs_static so the HTML entity table is decoded as UTF-8.
          contentType: 'application/javascript; charset=utf-8',
          path: join(__dirname, '../../trusted-server-js/dist/tsjs-gpt.js'),
        })
      case origin + '/integrations/gpt/tag/js/gpt.js?x=1&y=3':
        return route.fulfill({
          contentType: 'application/javascript',
          body: 'window.proxyRan = true',
        })
      default:
        return route.abort()
    }
  })
  await page.goto(origin)
  const result = await page.evaluate(() => ({
    inline: window.inlineRan,
    proxy: window.proxyRan,
    cell: document.querySelector('tr > td')?.textContent,
    sinks: window.sinks,
  }))
  assert.deepEqual(result, {
    inline: true,
    proxy: true,
    cell: 'publisher',
    sinks: ['Document write', 'Document writeln'],
  })
})

test('relative GPT writes use the first effective base before the request starts', async (t) => {
  const browser = await chromium.launch()
  t.after(() => browser.close())
  const origin = 'https://publisher.example.com'
  const base = '<base href="https://securepubads.g.doubleclick.net/tag/">'
  const script = '<script src="js/gpt.js?x=1&amp;y=3"></script>'
  const proxy = origin + '/integrations/gpt/tag/js/gpt.js?x=1&y=3'
  const local = origin + '/js/gpt.js?x=1&y=3'
  const changeBase = `<script>document.querySelector('base').href = '/assets/'</script>`
  const restrictBase = `<meta http-equiv="Content-Security-Policy" content="base-uri 'self'">`
  const absolute = script.replace('js/gpt.js', 'https://securepubads.g.doubleclick.net/tag/js/gpt.js')
  const cases = [
    { name: 'late write discards the old base', late: true, head: base, html: script, expected: [local] },
    {
      name: 'late write accepts a new base',
      late: true,
      head: '<base href="/">',
      html: base + script,
      expected: [proxy],
    },
    {
      name: 'inline script changes the base before a relative source',
      head: base,
      html: changeBase + script + absolute,
      expected: [origin + '/assets/js/gpt.js?x=1&y=3', proxy],
    },
    {
      name: 'written policy blocks a later base',
      html: restrictBase + base + script + absolute,
      expected: [local, proxy],
    },
    {
      name: 'inert JSON keeps the existing base',
      head: base,
      html: '<script type="application/json">{}</script>' + script,
      expected: [proxy],
    },
    { name: 'existing base', head: base, html: script, expected: [proxy] },
    { name: 'written base', html: base + script, expected: [proxy] },
    { name: 'source order', html: script + base + script, expected: [local, proxy] },
    { name: 'earlier publisher base', head: '<base href="/">', html: base + script, expected: [local] },
    { name: 'blocked base', policy: "base-uri 'self'", html: base + script, expected: [local] },
  ]

  for (const { name, head = '', html, policy = '', late = false, expected } of cases) {
    await t.test(name, async (t) => {
      const page = await browser.newPage()
      t.after(() => page.close())
      const requests = []
      const write = `<script>document.write(${JSON.stringify(html).replaceAll('<', '\\u003c')});</script>`
      const body = `<!doctype html>${head}
        <script>window.__tsjs_gpt_enabled = true; window.executed = 0;</script>
        <script src="${origin}/bundle.js"></script>
        ${late ? '' : write}`
      await page.route('**/*', (route) => {
        const url = route.request().url()
        if (url === origin + '/') {
          return route.fulfill({
            contentType: 'text/html',
            headers: { 'Content-Security-Policy': policy },
            body,
          })
        }
        if (url === origin + '/bundle.js') {
          return route.fulfill({
            contentType: 'application/javascript; charset=utf-8',
            path: join(__dirname, '../../trusted-server-js/dist/tsjs-gpt.js'),
          })
        }
        // Mutation observers can change script.src after the browser starts the request.
        requests.push(url)
        return route.fulfill({ contentType: 'application/javascript', body: 'window.executed++' })
      })
      await page.goto(origin)
      if (late) {
        assert.equal(await page.locator('base').count(), 1)
        await page.evaluate((markup) => {
          document.write(markup)
          document.close()
        }, html)
        await page.waitForFunction(() => document.readyState === 'complete')
        assert.equal(await page.locator('script[src$="/bundle.js"]').count(), 0)
      }
      assert.deepEqual(requests, expected)
      assert.equal(await page.evaluate(() => window.executed), expected.length)
    })
  }
})
