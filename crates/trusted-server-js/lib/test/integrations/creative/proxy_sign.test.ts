import { afterEach, describe, expect, it, vi } from 'vitest';

import {
  shouldProxyExternalUrl,
  signProxyUrl,
} from '../../../src/integrations/creative/proxy_sign';

const ORIGINAL_FETCH = global.fetch;

describe('creative/proxy_sign.ts', () => {
  afterEach(() => {
    global.fetch = ORIGINAL_FETCH;
  });

  it('only signs proxyable external HTTP resources', () => {
    const cases = [
      ['https://cdn.example/ad.js', true],
      ['http://cdn.example/pixel.gif', true],
      ['data:image/png;base64,AAAA', false],
      ['javascript:alert(1)', false],
      ['/first-party/proxy?foo=1', false],
      [`${location.origin}/first-party/proxy?foo=1`, false],
      ['https://foreign.example/first-party/proxy?foo=1', true],
    ] as const;
    for (const [url, expected] of cases) {
      expect(shouldProxyExternalUrl(url), url).toBe(expected);
    }
  });

  it('uses the captured endpoint rather than a different parent stamp for signing', async () => {
    const descriptor = Object.getOwnPropertyDescriptor(document, 'currentScript');
    const stampDescriptor = Object.getOwnPropertyDescriptor(window, '__tsCreativeOrigin');
    Object.defineProperty(window, '__tsCreativeOrigin', {
      configurable: true,
      value: 'https://publisher.example',
    });
    const script = Object.assign(document.createElement('script'), {
      src: 'https://ads.example.com/static/tsjs=tsjs-unified.min.js?v=hash',
    });
    Object.defineProperty(document, 'currentScript', { configurable: true, value: script });
    vi.resetModules();

    try {
      const { shouldProxyExternalUrl: shouldProxy, signProxyUrl: sign } =
        await import('../../../src/integrations/creative/proxy_sign');
      expect(shouldProxy('https://ads.example.com/first-party/proxy?token=1')).toBe(false);
      expect(shouldProxy('https://ads.example.com/first-party/proxy-extra?token=1')).toBe(true);
      expect(shouldProxy('https://foreign.example/first-party/proxy?token=1')).toBe(true);
      const signed = 'https://ads.example.com/first-party/proxy?token=1';
      const fetchMock = vi.fn().mockResolvedValue({
        ok: true,
        json: async () => ({ href: signed }),
      });
      global.fetch = fetchMock as unknown as typeof fetch;
      expect(await sign('https://cdn.example/asset.js')).toEqual({
        outcome: 'signed',
        href: signed,
      });
      expect(fetchMock).toHaveBeenCalledWith(
        'https://ads.example.com/first-party/sign',
        expect.objectContaining({ method: 'POST', credentials: 'same-origin' })
      );
    } finally {
      if (descriptor) Object.defineProperty(document, 'currentScript', descriptor);
      else Reflect.deleteProperty(document, 'currentScript');
      if (stampDescriptor) Object.defineProperty(window, '__tsCreativeOrigin', stampDescriptor);
      else Reflect.deleteProperty(window, '__tsCreativeOrigin');
    }
  });

  it('posts to /first-party/sign and returns signed href', async () => {
    const signed =
      'https://ads.example.com/first-party/proxy?tsurl=https%3A%2F%2Fcdn.example%2Fasset.js&tstoken=tok&tsexp=1';
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      json: async () => ({ href: signed }),
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const result = await signProxyUrl('https://cdn.example/asset.js?cb=1');

    expect(fetchMock).toHaveBeenCalledWith(
      new URL('/first-party/sign', location.href).toString(),
      expect.objectContaining({
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        credentials: 'same-origin',
      })
    );
    expect(result).toEqual({ outcome: 'signed', href: signed });
  });

  it('returns fallback when fetch is unavailable', async () => {
    global.fetch = undefined as unknown as typeof fetch;
    const result = await signProxyUrl('https://cdn.example/asset.js');
    expect(result).toEqual({ outcome: 'fallback' });
  });

  it('distinguishes signing policy denial from an unusable signing response', async () => {
    const cases = [
      {
        name: 'policy rejection',
        response: new Response(null, { status: 403 }),
        outcome: 'blocked',
      },
      {
        name: 'other HTTP failure',
        response: new Response(null, { status: 500 }),
        outcome: 'fallback',
      },
      { name: 'missing href', response: new Response('{}', { status: 200 }), outcome: 'fallback' },
    ];
    for (const { name, response, outcome } of cases) {
      global.fetch = vi.fn().mockResolvedValue(response);
      expect(await signProxyUrl('https://cdn.example/asset.js'), name).toEqual({ outcome });
    }
  });

  it('skips the doomed POST in an opaque origin and returns fallback', async () => {
    // A sandboxed srcdoc creative without `allow-same-origin` has origin
    // "null": the JSON POST would preflight and fail, so signing bails out
    // without issuing the request.
    const originDescriptor = Object.getOwnPropertyDescriptor(window, 'origin');
    Object.defineProperty(window, 'origin', { value: 'null', configurable: true });
    const fetchMock = vi.fn();
    global.fetch = fetchMock as unknown as typeof fetch;

    try {
      const result = await signProxyUrl('https://cdn.example/asset.js');
      expect(result).toEqual({ outcome: 'fallback' });
      expect(fetchMock).not.toHaveBeenCalled();
    } finally {
      if (originDescriptor) {
        Object.defineProperty(window, 'origin', originDescriptor);
      } else {
        delete (window as { origin?: string }).origin;
      }
    }
  });
});
