import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  installGtmBeaconGuard,
  installGtmGuard,
  isGtmUrl,
  resetBeaconGuardState,
  resetGuardState,
  rewriteGtmUrl,
} from '../../../src/integrations/google_tag_manager/script_guard';
import { insertSdkElement } from '../../helpers/sdk_insertion';

const gtm = 'https://www.googletagmanager.com/gtm.js?id=GTM-TEST';
const ga = 'https://www.google-analytics.com/g/collect';
const unrelated = 'https://example.com/other-script.js';
const proxy = (path: string) => `${window.location.origin}/integrations/google_tag_manager${path}`;

describe('GTM URL handling', () => {
  it('classifies SDK URLs', () => {
    const cases = [
      ['https://www.googletagmanager.com/gtm.js?id=GTM-XXXX', true],
      ['https://www.googletagmanager.com/gtag/js?id=G-XXXX', true],
      ['//www.googletagmanager.com/gtm.js?id=GTM-XXXX', true],
      ['http://www.googletagmanager.com/gtm.js?id=GTM-XXXX', true],
      ['https://www.google-analytics.com/collect', true],
      ['https://www.google-analytics.com/g/collect', true],
      ['//www.google-analytics.com/collect', true],
      ['https://WWW.GOOGLETAGMANAGER.COM/gtm.js', true],
      ['https://WWW.GOOGLE-ANALYTICS.COM/collect', true],
      ['https://googletagmanager.com/gtm.js', false], // allow-domain: googletagmanager.com
      ['https://google-analytics.com/collect', false], // allow-domain: google-analytics.com
      ['https://example.com/gtm.js', false],
      ['https://cdn.example.com/www.googletagmanager.com.js', false],
      ['', false],
      [null as unknown as string, false],
      [undefined as unknown as string, false],
      ['https://www.googletagmanager.com/gtm.js', true],
      ['https://www.googletagmanager.com/gtag/js', true],
      ['https://www.googletagmanager.com/gtag.js', true],
      ['https://www.googletagmanager.com/ns.html', false],
      ['https://www.googletagmanager.com/other.js', false],
      ['https://www.google-analytics.com/analytics.js', false],
      ['https://www.google-analytics.com/collect?v=2&tid=G-TEST', true],
    ] as const;
    for (const [url, expected] of cases) {
      expect(isGtmUrl(url), String(url)).toBe(expected);
    }
  });

  it('rewrites to the publisher origin with the original path and query', () => {
    const cases = [
      ['https://www.googletagmanager.com/gtm.js', '/gtm.js'],
      ['https://www.googletagmanager.com/gtag/js', '/gtag/js'],
      ['https://www.google-analytics.com/collect', '/collect'],
      [ga, '/g/collect'],
      ['//www.googletagmanager.com/gtm.js', '/gtm.js'],
      ['//www.google-analytics.com/g/collect', '/g/collect'],
      [gtm, '/gtm.js?id=GTM-TEST'],
      [`${ga}?v=2&tid=G-TEST`, '/g/collect?v=2&tid=G-TEST'],
      [`${ga}?v=2`, '/g/collect?v=2'],
      [`${gtm}&l=dataLayer`, '/gtm.js?id=GTM-TEST&l=dataLayer'],
    ];
    for (const [url, path] of cases) {
      expect(rewriteGtmUrl(url), url).toBe(proxy(path));
    }
  });
});

describe('GTM SDK insertion', () => {
  beforeEach(installGtmGuard);
  afterEach(resetGuardState);

  it('preserves script routing and metadata through both insertion methods', () => {
    const metadata = { async: '', 'data-nscript': 'afterInteractive' };
    const script = insertSdkElement('script', gtm, {
      attributes: metadata,
      prepare(element) {
        element.async = true;
      },
    });
    expect(script.src).toBe(proxy('/gtm.js?id=GTM-TEST'));
    expect(script.async).toBe(true);
    for (const [name, value] of Object.entries(metadata)) {
      expect(script.getAttribute(name), name).toBe(value);
    }
    for (const method of ['insertBefore', 'insertBefore null'] as const) {
      expect(insertSdkElement('script', gtm, { method }).src, method).toBe(
        proxy('/gtm.js?id=GTM-TEST')
      );
    }
    expect(insertSdkElement('script', ga).src).toBe(proxy('/g/collect'));
    const unsupported = 'https://www.googletagmanager.com/ns.html?id=GTM-TEST';
    expect(insertSdkElement('script', unsupported).src).toBe(unsupported);
    expect(insertSdkElement('script', unrelated).src).toBe(unrelated);
    const image = 'https://www.googletagmanager.com/image.png';
    expect(insertSdkElement('img', image).src).toBe(image);
  });

  it('routes matching script preloads and passes through other preloads', () => {
    const cases = [
      { name: 'matching script', url: gtm, as: 'script', expected: proxy('/gtm.js?id=GTM-TEST') },
      { name: 'non-script', url: gtm, as: 'style', expected: gtm },
      { name: 'unrelated script', url: unrelated, as: 'script', expected: unrelated },
    ];
    for (const { name, url, as, expected } of cases) {
      const link = insertSdkElement('link', url, { attributes: { rel: 'preload', as } });
      expect(link.href, name).toBe(expected);
    }
  });
});

describe('GTM Beacon Guard', () => {
  let originalSendBeacon: typeof navigator.sendBeacon;
  let originalFetch: typeof window.fetch;
  let sendBeaconSpy: ReturnType<typeof vi.fn>;
  let fetchSpy: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    originalSendBeacon = navigator.sendBeacon;
    originalFetch = window.fetch;

    sendBeaconSpy = vi.fn(() => true);
    navigator.sendBeacon = sendBeaconSpy;
    fetchSpy = vi.fn(() => Promise.resolve(new Response('', { status: 200 })));
    window.fetch = fetchSpy;

    installGtmBeaconGuard();
  });

  afterEach(() => {
    resetBeaconGuardState();
    navigator.sendBeacon = originalSendBeacon;
    window.fetch = originalFetch;
  });

  it('routes beacons for both Analytics hosts without changing path, query, or payload', () => {
    const cases = [
      [`${ga}?v=2&tid=G-TEST&cid=123`, proxy('/g/collect?v=2&tid=G-TEST&cid=123'), ''],
      [
        'https://analytics.google.com/g/collect?v=2&tid=G-TEST',
        proxy('/g/collect?v=2&tid=G-TEST'),
        '',
      ],
      [unrelated, unrelated, 'data'],
    ] as const;
    for (const [url, expected, data] of cases) {
      navigator.sendBeacon(url, data);
      expect(sendBeaconSpy, url).toHaveBeenLastCalledWith(expected, data);
    }
  });

  it('routes Analytics fetches to the publisher origin', async () => {
    await window.fetch(`${ga}?v=2&tid=G-TEST`);
    expect(fetchSpy.mock.calls[0][0]).toBe(proxy('/g/collect?v=2&tid=G-TEST'));
  });
});
