import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { AdUnit } from '../../src/core/types';
import {
  APS_PREBID_CREATIVE_RUNNER_URL,
  APS_RENDERING_MODE_ATTRIBUTE_NAME,
} from '../../src/integrations/aps/render';
import envelope from '../fixtures/aps-renderer-v1.json';

describe('request.requestAds', () => {
  let originalFetch: typeof globalThis.fetch;

  beforeEach(() => {
    vi.resetModules();
    vi.useFakeTimers();
    document.body.innerHTML = '';
    originalFetch = globalThis.fetch;
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('sends fetch and renders creatives via iframe from response', async () => {
    const creativeHtml =
      '<div>Test Creative<img src="/first-party/proxy?tsurl=...">' +
      '<a href="mailto:test@example.com">Contact</a><img src="https://example.com/ad.png" alt="ad"></div>';
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => ({
        seatbid: [
          {
            seat: 'trusted-server',
            bid: [{ impid: 'slot1', adm: creativeHtml, crid: 'creative-1' }],
          },
        ],
      }),
    });

    const { addAdUnits } = await import('../../src/core/registry');
    const { log } = await import('../../src/core/log');
    const { requestAds } = await import('../../src/core/request');
    const infoSpy = vi.spyOn(log, 'info').mockImplementation(() => undefined);

    document.body.innerHTML = '<div id="slot1"></div>';
    addAdUnits({ code: 'slot1', mediaTypes: { banner: { sizes: [[300, 250]] } } });

    requestAds();
    await vi.advanceTimersByTimeAsync(0);

    expect(globalThis.fetch).toHaveBeenCalled();

    // Verify iframe was created with creative HTML in srcdoc
    const iframe = document.querySelector('#slot1 iframe') as HTMLIFrameElement | null;
    expect(iframe).toBeTruthy();
    expect(iframe!.srcdoc).toContain(creativeHtml);
    expect(iframe!.srcdoc).not.toContain('tsjs-creative_load');
    const creative = new DOMParser().parseFromString(iframe!.srcdoc, 'text/html');
    expect(creative.body.textContent).toContain('Test Creative');
    expect(creative.querySelector('img')?.getAttribute('src')).toBe('/first-party/proxy?tsurl=...');
    expect(creative.querySelector('a')?.getAttribute('href')).toBe('mailto:test@example.com');
    expect(creative.querySelector('img[alt="ad"]')?.getAttribute('src')).toBe(
      'https://example.com/ad.png'
    );

    const renderCall = infoSpy.mock.calls.find(
      ([message]) => message === 'renderCreativeInline: rendered'
    );
    expect(renderCall?.[1]).toEqual(
      expect.objectContaining({
        slotId: 'slot1',
        seat: 'trusted-server',
        creativeId: 'creative-1',
        originalLength: creativeHtml.length,
      })
    );
  });

  it('notifies only the current loaded creative, once per notice and again on refresh', async () => {
    const nurl = 'https://ads.example.com/win';
    const burl = 'https://ads.example.com/bill';
    const winner = { id: 'bid', impid: 'slot1', adm: '<div>Ad</div>', nurl, burl };
    const fetch = vi.fn().mockResolvedValue({
      ok: true,
      headers: { get: () => 'application/json' },
      json: async () => ({
        seatbid: [
          {
            bid: [
              winner,
              { ...winner, impid: 'missing' },
              { ...winner, impid: 'invalid', adm: ' ' },
            ],
          },
        ],
      }),
    });
    globalThis.fetch = fetch;
    const { requestAds } = await import('../../src/core/request');
    document.body.innerHTML = '<div id="slot1"></div><div id="invalid"></div>';

    async function requestFrame() {
      requestAds();
      await vi.advanceTimersByTimeAsync(0);
      return document.querySelector<HTMLIFrameElement>('#slot1 iframe')!;
    }
    const notices = () => fetch.mock.calls.map(([url]) => url).filter((url) => url !== '/auction');
    // jsdom doesn't execute srcdoc. Chromium exercises the external reporter;
    // here deliver its message from the actual frame, including after removal.
    function loadDocument(iframe: HTMLIFrameElement) {
      const source = iframe.contentWindow;
      const script = new DOMParser()
        .parseFromString(iframe.srcdoc, 'text/html')
        .querySelector('head script')!;
      expect(script.getAttribute('src')).toBe(
        `${location.origin}/static/tsjs=tsjs-creative_load.min.js`
      );
      const data = script.getAttribute('data-report');
      return () => window.dispatchEvent(new MessageEvent('message', { source, data }));
    }
    const stale = loadDocument(await requestFrame());
    const current = await requestFrame();
    const loaded = loadDocument(current);
    stale();
    current.dispatchEvent(new Event('load'));
    expect(notices()).toEqual([]);
    loaded();
    loadDocument(current)();
    expect(notices()).toEqual([nurl, burl]);

    loadDocument(await requestFrame())();
    expect(notices()).toEqual([nurl, burl, nurl, burl]);
  });

  it('dispatches a valid APS descriptor to the opaque static renderer route', async () => {
    const apsBid = envelope.seatbid[0].bid[0];
    const renderer = {
      type: 'aps',
      version: 1,
      accountId: 'example-account-id',
      bidId: apsBid.id,
      tagType: apsBid.ext.tagtype,
      creativeUrl: apsBid.ext.creativeurl,
      aaxResponse: btoa(JSON.stringify(envelope)),
      width: apsBid.w,
      height: apsBid.h,
    };
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => ({
        seatbid: [
          {
            seat: 'aps',
            bid: [
              {
                impid: 'slot1',
                price: 1.23,
                w: 300,
                h: 250,
                ext: { trusted_server: { renderer } },
              },
            ],
          },
        ],
      }),
    });

    const { addAdUnits } = await import('../../src/core/registry');
    const { requestAds } = await import('../../src/core/request');
    document.body.innerHTML = '<div id="slot1"><span>existing</span></div>';
    addAdUnits({
      code: 'slot1',
      mediaTypes: { banner: { sizes: [[300, 250]] } },
    } satisfies AdUnit);

    requestAds();
    await vi.advanceTimersByTimeAsync(0);

    const iframe = document.querySelector('#slot1 iframe') as HTMLIFrameElement | null;
    expect(iframe).not.toBeNull();
    const url = new URL(iframe!.src);
    expect(url.origin).toBe(location.origin);
    expect(url.pathname).toBe('/integrations/aps/renderer');
    expect(iframe!.srcdoc).toBe('');
    expect(iframe!.getAttribute('sandbox')?.split(' ').sort()).toEqual([
      'allow-forms',
      'allow-pointer-lock',
      'allow-popups',
      'allow-popups-to-escape-sandbox',
      'allow-scripts',
      'allow-top-navigation-by-user-activation',
    ]);
    expect(document.querySelector('#slot1 span')).not.toBeNull();

    const postMessage = vi.spyOn(iframe!.contentWindow!, 'postMessage');
    iframe!.dispatchEvent(new Event('load'));
    expect(document.querySelector('#slot1 span')).not.toBeNull();
    expect(postMessage).toHaveBeenCalledWith(expect.objectContaining({ renderer }), '*');

    const message = postMessage.mock.calls[0][0] as { nonce: string };
    expect(message.nonce).toBeTruthy();
    expect(url.hash).toBe(`#tsaps=${message.nonce}`);
    window.dispatchEvent(
      new MessageEvent('message', {
        data: { message: 'trusted-server/aps/renderer-ready', nonce: message.nonce },
        source: iframe!.contentWindow,
      })
    );
    expect(document.querySelector('#slot1 span')).toBeNull();
  });

  it('contract test: renders a direct APS bid through the injected native runner', async () => {
    const apsBid = envelope.seatbid[0].bid[0];
    const renderer = {
      type: 'aps' as const,
      version: 1 as const,
      accountId: 'example-account-id',
      bidId: apsBid.id,
      tagType: apsBid.ext.tagtype as 'iframe',
      creativeUrl: apsBid.ext.creativeurl,
      aaxResponse: btoa(JSON.stringify(envelope)),
      width: apsBid.w,
      height: apsBid.h,
    };
    const publisherScript = document.createElement('script');
    publisherScript.setAttribute(APS_RENDERING_MODE_ATTRIBUTE_NAME, 'publisher_native');
    const currentScriptSpy = vi
      .spyOn(document, 'currentScript', 'get')
      .mockReturnValue(publisherScript);
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => ({
        seatbid: [
          {
            seat: 'aps',
            bid: [{ impid: 'slot1', ext: { trusted_server: { renderer } } }],
          },
        ],
      }),
    });

    try {
      const { addAdUnits } = await import('../../src/core/registry');
      const { requestAds } = await import('../../src/core/request');
      currentScriptSpy.mockRestore();
      document.body.innerHTML = '<div id="slot1"><span>existing</span></div>';
      addAdUnits({ code: 'slot1', mediaTypes: { banner: { sizes: [[300, 250]] } } });

      requestAds();
      await vi.advanceTimersByTimeAsync(0);
      const frame = document.querySelector<HTMLIFrameElement>('#slot1 iframe')!;
      const runner = frame.contentDocument?.querySelector<HTMLScriptElement>('script');
      expect(runner).not.toBeNull();
      const frameWindow = frame.contentWindow as unknown as {
        _aps: Map<string, { queue: Array<CustomEvent<Record<string, string>>> }>;
      };
      const queued = frameWindow._aps.get(renderer.accountId)?.queue[0];

      expect(frame.getAttribute('sandbox')).toBeNull();
      expect(runner!.src).toBe(APS_PREBID_CREATIVE_RUNNER_URL);
      expect(queued?.type).toBe('prebid/creative/render');
      expect(queued?.detail).toEqual({
        aaxResponse: renderer.aaxResponse,
        seatBidId: renderer.bidId,
      });
      expect(document.querySelector('#slot1 span')).not.toBeNull();

      runner!.dispatchEvent(new Event('load'));
      await Promise.resolve();
      expect(document.querySelector('#slot1 span')).toBeNull();
      expect(frame.style.display).toBe('');
    } finally {
      currentScriptSpy.mockRestore();
    }
  });

  it('does not mutate the slot for an invalid APS descriptor', async () => {
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => ({
        seatbid: [
          {
            seat: 'aps',
            bid: [
              {
                impid: 'slot1',
                ext: {
                  trusted_server: {
                    renderer: { type: 'aps', version: 1, aaxResponse: 'invalid' },
                  },
                },
              },
            ],
          },
        ],
      }),
    });

    const { addAdUnits } = await import('../../src/core/registry');
    const { requestAds } = await import('../../src/core/request');
    document.body.innerHTML = '<div id="slot1"><span>existing</span></div>';
    addAdUnits({
      code: 'slot1',
      mediaTypes: { banner: { sizes: [[300, 250]] } },
    } satisfies AdUnit);

    requestAds();
    await vi.advanceTimersByTimeAsync(0);

    expect(document.querySelector('#slot1 iframe')).toBeNull();
    expect(document.querySelector('#slot1 span')).not.toBeNull();
  });

  it('does not render when the auction response is non-JSON or fetch rejects', async () => {
    const cases = [
      {
        name: 'non-JSON',
        fetch: vi.fn().mockResolvedValue({
          ok: true,
          status: 200,
          headers: { get: () => 'text/plain' },
          json: async () => ({}),
        }),
      },
      { name: 'network rejection', fetch: vi.fn().mockRejectedValue(new Error('network-error')) },
    ];
    const { addAdUnits } = await import('../../src/core/registry');
    const { requestAds } = await import('../../src/core/request');
    document.body.innerHTML = '<div id="slot1"></div>';
    addAdUnits({ code: 'slot1', mediaTypes: { banner: { sizes: [[300, 250]] } } });

    for (const row of cases) {
      globalThis.fetch = row.fetch;
      requestAds();
      await vi.advanceTimersByTimeAsync(0);

      expect(row.fetch, row.name).toHaveBeenCalled();
      expect(document.querySelector('iframe'), row.name).toBeNull();
    }
  });

  it('rejects malformed or blank creative HTML without blanking the slot', async () => {
    const cases = [
      {
        name: 'non-string HTML',
        adm: { html: '<div>bad</div>' },
        creativeId: 'creative-invalid',
        reason: 'invalid-creative-html',
      },
      {
        name: 'blank HTML',
        adm: '   ',
        creativeId: 'creative-empty',
        reason: 'empty-after-sanitize',
      },
    ];
    const { addAdUnits } = await import('../../src/core/registry');
    const { log } = await import('../../src/core/log');
    const { requestAds } = await import('../../src/core/request');
    const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => undefined);

    document.body.innerHTML = '<div id="slot1"><span>existing</span></div>';
    const original = document.querySelector('#slot1 span');
    addAdUnits({ code: 'slot1', mediaTypes: { banner: { sizes: [[300, 250]] } } });

    for (const { name, adm, creativeId, reason } of cases) {
      warnSpy.mockClear();
      globalThis.fetch = vi.fn().mockResolvedValue({
        ok: true,
        status: 200,
        headers: { get: () => 'application/json' },
        json: async () => ({
          seatbid: [{ seat: 'appnexus', bid: [{ impid: 'slot1', adm, crid: creativeId }] }],
        }),
      });

      requestAds();
      await vi.advanceTimersByTimeAsync(0);

      expect(document.querySelector('#slot1 iframe'), name).toBeNull();
      expect(document.querySelector('#slot1')?.firstChild, name).toBe(original);
      expect(document.querySelector('#slot1')?.innerHTML, name).toBe('<span>existing</span>');
      const rejectionCall = warnSpy.mock.calls.find(
        ([message]) => message === 'renderCreativeInline: rejected creative'
      );
      expect(rejectionCall?.[1], name).toMatchObject({
        slotId: 'slot1',
        seat: 'appnexus',
        creativeId,
        rejectionReason: reason,
      });
      expect(JSON.stringify(rejectionCall), name).not.toContain('[object Object]');
      expect(JSON.stringify(rejectionCall), name).not.toContain('<div>bad</div>');
    }
  });

  it('does not blank the slot when a later bid for the same slot is rejected', async () => {
    // Regression: multi-bid scenario where a rejected bid must not erase an earlier
    // successful render into the same slot.
    const goodCreative = '<div>Safe Ad</div>';
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => ({
        seatbid: [
          {
            seat: 'seat-a',
            bid: [{ impid: 'slot1', adm: goodCreative, crid: 'creative-good' }],
          },
          {
            // Non-string adm is rejected client-side as invalid-creative-html.
            seat: 'seat-b',
            bid: [{ impid: 'slot1', adm: { html: '<div>bad</div>' }, crid: 'creative-bad' }],
          },
        ],
      }),
    });

    const { addAdUnits } = await import('../../src/core/registry');
    const { requestAds } = await import('../../src/core/request');

    document.body.innerHTML = '<div id="slot1"></div>';
    addAdUnits({ code: 'slot1', mediaTypes: { banner: { sizes: [[300, 250]] } } });

    requestAds();
    await vi.advanceTimersByTimeAsync(0);

    // The good creative should have rendered; the bad one should not have blanked it.
    const iframe = document.querySelector('#slot1 iframe') as HTMLIFrameElement | null;
    expect(iframe).toBeTruthy();
    expect(iframe!.srcdoc).toContain(goodCreative);
  });

  it('skips iframe insertion when slot is missing', async () => {
    // mock fetch for unified auction endpoint - returns inline HTML
    globalThis.fetch = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      headers: { get: () => 'application/json' },
      json: async () => ({
        seatbid: [
          {
            bid: [{ impid: 'missing-slot', adm: '<div>Creative for missing slot</div>' }],
          },
        ],
      }),
    });

    const { addAdUnits } = await import('../../src/core/registry');
    const { requestAds } = await import('../../src/core/request');

    addAdUnits({ code: 'missing-slot', mediaTypes: { banner: { sizes: [[300, 250]] } } });
    requestAds();

    await vi.advanceTimersByTimeAsync(0);

    // No iframe should be inserted because the slot isn't present in DOM
    const iframe = document.querySelector('iframe');
    expect(iframe).toBeNull();
  });
});
