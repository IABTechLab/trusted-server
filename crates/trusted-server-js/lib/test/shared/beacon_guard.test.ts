import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

import { createBeaconGuard, BeaconGuardConfig } from '../../src/shared/beacon_guard';

describe('Beacon Guard', () => {
  let originalSendBeacon: typeof navigator.sendBeacon;
  let originalFetch: typeof window.fetch;
  let sendBeaconSpy: ReturnType<typeof vi.fn>;
  let fetchSpy: ReturnType<typeof vi.fn>;
  let config: BeaconGuardConfig;

  beforeEach(() => {
    // Save originals
    originalSendBeacon = navigator.sendBeacon;
    originalFetch = window.fetch;

    // Create spies that simulate real sendBeacon/fetch behaviour
    sendBeaconSpy = vi.fn(() => true);
    navigator.sendBeacon = sendBeaconSpy;

    fetchSpy = vi.fn(() => Promise.resolve(new Response('', { status: 200 })));
    window.fetch = fetchSpy;

    config = {
      name: 'Test',
      isTargetUrl: (url: string) => new URL(url).hostname === 'analytics.example.com',
      rewriteUrl: (url: string) =>
        url.replace(/https?:\/\/analytics\.example\.com/, 'http://localhost/proxy'),
    };
  });

  afterEach(() => {
    navigator.sendBeacon = originalSendBeacon;
    window.fetch = originalFetch;
  });

  it('installs and resets the same guard without double-patching', async () => {
    const guard = createBeaconGuard(config);
    expect(guard.isInstalled()).toBe(false);

    guard.install();
    expect(guard.isInstalled()).toBe(true);
    const patchedSendBeacon = navigator.sendBeacon;
    const patchedFetch = window.fetch;
    guard.install();

    expect(navigator.sendBeacon).toBe(patchedSendBeacon);
    expect(window.fetch).toBe(patchedFetch);
    guard.reset();
    expect(guard.isInstalled()).toBe(false);
    const url = 'https://analytics.example.com/g/collect';
    navigator.sendBeacon(url, 'data');
    await window.fetch(url);
    expect(sendBeaconSpy).toHaveBeenCalledExactlyOnceWith(url, 'data');
    expect(fetchSpy).toHaveBeenCalledExactlyOnceWith(url);
  });

  it('routes matching beacons and forwards both matching and unrelated payloads', () => {
    const guard = createBeaconGuard(config);
    guard.install();
    const body = JSON.stringify({ event: 'page_view' });
    const cases = [
      {
        url: 'https://analytics.example.com/g/collect?v=2',
        expected: 'http://localhost/proxy/g/collect?v=2',
        body,
      },
      {
        url: 'https://other.example.com/track',
        expected: 'https://other.example.com/track',
        body: 'data',
      },
    ];
    for (const row of cases) {
      navigator.sendBeacon(row.url, row.body);
      expect(sendBeaconSpy, row.url).toHaveBeenLastCalledWith(row.expected, row.body);
    }
  });

  describe('fetch interception', () => {
    it('routes matching fetch strings and keeps caller request options', async () => {
      const guard = createBeaconGuard(config);
      guard.install();
      const init: RequestInit = { method: 'POST', body: 'payload' };
      const cases = [
        {
          url: 'https://analytics.example.com/g/collect?v=2',
          expected: 'http://localhost/proxy/g/collect?v=2',
          init,
        },
        {
          url: 'https://other.example.com/api',
          expected: 'https://other.example.com/api',
          init: undefined,
        },
      ];
      for (const row of cases) {
        await window.fetch(row.url, row.init);
        expect(fetchSpy, row.url).toHaveBeenLastCalledWith(row.expected, row.init);
        expect(fetchSpy.mock.lastCall?.[1], row.url).toBe(row.init);
      }
    });

    it('should handle Request object input', async () => {
      const guard = createBeaconGuard(config);
      guard.install();

      const request = new Request('https://analytics.example.com/g/collect?tid=G-TEST');
      await window.fetch(request);

      // The spy should receive a new Request with the rewritten URL
      const calledArg = fetchSpy.mock.calls[0][0];
      expect(calledArg).toBeInstanceOf(Request);
      expect(calledArg.url).toContain('/proxy/g/collect?tid=G-TEST');
    });

    it('should handle URL object input', async () => {
      const guard = createBeaconGuard(config);
      guard.install();

      const url = new URL('https://analytics.example.com/g/collect');
      await window.fetch(url);

      expect(fetchSpy).toHaveBeenCalledWith('http://localhost/proxy/g/collect', undefined);
    });
  });

  describe('multiple guards', () => {
    it('should allow independent guards to coexist', () => {
      const config2: BeaconGuardConfig = {
        name: 'Other',
        isTargetUrl: (url: string) => new URL(url).hostname === 'other.example.com',
        rewriteUrl: (url: string) => `http://localhost/other-proxy${new URL(url).pathname}`,
      };

      const guard1 = createBeaconGuard(config);
      const guard2 = createBeaconGuard(config2);

      guard1.install();
      guard2.install();

      expect(guard1.isInstalled()).toBe(true);
      expect(guard2.isInstalled()).toBe(true);
      const cases = [
        ['https://analytics.example.com/collect', 'http://localhost/proxy/collect'],
        ['https://other.example.com/track', 'http://localhost/other-proxy/track'],
        ['https://publisher.example/track', 'https://publisher.example/track'],
        // Longer hosts that contain a target host must pass through unchanged.
        [
          'https://analytics.example.com.lookalike.example/collect',
          'https://analytics.example.com.lookalike.example/collect',
        ],
        [
          'https://other.example.com.lookalike.example/track',
          'https://other.example.com.lookalike.example/track',
        ],
      ];
      for (const [url, expected] of cases) {
        navigator.sendBeacon(url, 'payload');
        expect(sendBeaconSpy, url).toHaveBeenLastCalledWith(expected, 'payload');
      }
      expect(sendBeaconSpy).toHaveBeenCalledTimes(cases.length);
    });
  });
});
