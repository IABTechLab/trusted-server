import { afterEach, expect, it, vi } from 'vitest';

import { importCreativeModule } from './helpers';

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it('applies the settled signer decision to image and iframe source setters', async () => {
  vi.resetModules();
  vi.useFakeTimers();
  const fetch = vi.fn();
  vi.stubGlobal('fetch', fetch);
  const { log } = await import('../../../src/core/log');
  const warn = vi.spyOn(log, 'warn').mockImplementation(() => undefined);
  await importCreativeModule({ renderGuard: true });

  const elements = [
    { name: 'image', create: () => new Image(), existing: '/existing.png' },
    { name: 'iframe', create: () => document.createElement('iframe'), existing: null },
  ];
  for (const { name, create, existing } of elements) {
    for (const outcome of ['signed', 'blocked', 'fallback']) {
      const label = `${name} / ${outcome}`;
      const element = create();
      if (existing) element.src = existing;
      const initial = existing ? `${location.origin}${existing}` : '';
      const base = `https://assets.example.com/${name}`;
      const raw = `${base}?case=${outcome}`;
      const signed = `https://ads.example.com/first-party/proxy?tsurl=${encodeURIComponent(base)}&case=${outcome}&tsexp=1&tstoken=fixture`;
      let resolve!: (response: Response) => void;
      let reject!: (error: Error) => void;
      fetch.mockClear().mockReturnValue(
        new Promise<Response>((pass, fail) => {
          resolve = pass;
          reject = fail;
        })
      );
      warn.mockClear();

      element.src = raw;
      expect(element.getAttribute('src'), `${label} / pending`).toBe(existing);
      expect(fetch, label).toHaveBeenCalledWith(
        expect.stringContaining('/first-party/sign'),
        expect.objectContaining({ method: 'POST' })
      );

      if (outcome === 'signed') {
        resolve(new Response(JSON.stringify({ href: signed }), { status: 200 }));
      } else if (outcome === 'blocked') {
        resolve(new Response(null, { status: 403 }));
      } else {
        reject(new Error('network'));
      }
      await vi.advanceTimersByTimeAsync(0);

      if (outcome === 'blocked') {
        // The unchanged src alone could pass before the guard consumes the 403.
        expect(warn, label).toHaveBeenCalledWith(
          `tsjs-creative:${name}: blocked dynamic ${name} src`,
          { raw }
        );
        expect(element.getAttribute('src'), label).toBe(existing);
        expect(element.src, label).toBe(initial);
      } else {
        const expected = outcome === 'signed' ? signed : raw;
        // The getter reports a pending assignment, so only the attribute proves it was applied.
        expect(element.getAttribute('src'), label).toBe(expected);
        expect(element.src, label).toBe(expected);
      }
    }
  }
});
