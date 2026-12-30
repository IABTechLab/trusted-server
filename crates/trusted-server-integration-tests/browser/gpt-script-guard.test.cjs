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
