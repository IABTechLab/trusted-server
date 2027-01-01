import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';

import { FIRST_PARTY_CLICK, MUTATED_CLICK, PROXY_RESPONSE, importCreativeModule } from './helpers';

const ORIGINAL_FETCH = global.fetch;

// The guard persists validated, absolutized URLs (resolved against the pinned
// trusted base), so expectations compare against the absolute forms.
const absolute = (url: string): string => new URL(url, location.href).toString();
const REBUILD_PREFIX = absolute('/first-party/proxy-rebuild?');

describe('creative/click.ts', () => {
  beforeEach(() => {
    vi.resetModules();
    document.body.innerHTML = '';
  });

  afterEach(() => {
    global.fetch = ORIGINAL_FETCH;
    vi.useRealTimers();
  });

  it('repairs anchors via proxy rebuild fallback when fetch is unavailable', async () => {
    vi.useFakeTimers();
    global.fetch = undefined as unknown as typeof fetch;

    const anchor = document.createElement('a');
    anchor.setAttribute('data-tsclick', FIRST_PARTY_CLICK);
    anchor.setAttribute('href', FIRST_PARTY_CLICK);
    document.body.appendChild(anchor);

    await importCreativeModule();

    anchor.setAttribute('href', `${MUTATED_CLICK}&adurl=https://example.com/offer?utm=1`);

    await Promise.resolve();
    await vi.runAllTimersAsync();

    const finalHref = anchor.getAttribute('href') ?? '';
    expect(finalHref.startsWith(REBUILD_PREFIX)).toBe(true);
    const add = new URL(finalHref).searchParams.get('add');
    expect(JSON.parse(add ?? 'null')).toEqual({
      bar: '2',
      adurl: 'https://example.com/offer?utm=1',
    });
    expect(finalHref).toContain('del=%5B%22foo%22%5D');
  });

  it('targets the captured script origin for rebuild requests and fallbacks', async () => {
    vi.useFakeTimers();
    const descriptor = Object.getOwnPropertyDescriptor(document, 'currentScript');
    const script = Object.assign(document.createElement('script'), {
      src: 'https://ads.example.com:8443/static/tsjs=tsjs-unified.min.js?v=hash',
    });
    Object.defineProperty(document, 'currentScript', { configurable: true, value: script });
    const fetchMock = vi.fn().mockRejectedValue(new Error('network'));
    global.fetch = fetchMock as unknown as typeof fetch;

    try {
      const anchor = document.createElement('a');
      anchor.setAttribute('data-tsclick', FIRST_PARTY_CLICK);
      anchor.setAttribute('href', FIRST_PARTY_CLICK);
      document.body.appendChild(anchor);
      await importCreativeModule();
      anchor.setAttribute('href', MUTATED_CLICK);
      await Promise.resolve();
      await vi.runAllTimersAsync();

      expect(fetchMock.mock.calls.map((call) => call[0])).toContain(
        'https://ads.example.com:8443/first-party/proxy-rebuild'
      );
    } finally {
      if (descriptor) Object.defineProperty(document, 'currentScript', descriptor);
      else Reflect.deleteProperty(document, 'currentScript');
    }
  });

  it('updates anchors using proxy rebuild response payload', async () => {
    vi.useFakeTimers();

    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      json: async () => ({ href: PROXY_RESPONSE }),
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const anchor = document.createElement('a');
    anchor.setAttribute('data-tsclick', FIRST_PARTY_CLICK);
    anchor.setAttribute('href', FIRST_PARTY_CLICK);
    document.body.appendChild(anchor);

    await importCreativeModule();

    anchor.setAttribute('href', MUTATED_CLICK);

    await Promise.resolve();
    await vi.runAllTimersAsync();

    expect(fetchMock).toHaveBeenCalled();
    const call = fetchMock.mock.calls[0];
    expect(call[0]).toBe('http://localhost:3000/first-party/proxy-rebuild');
    const payload = JSON.parse(call[1]?.body as string);
    expect(payload).toEqual({
      tsclick: FIRST_PARTY_CLICK,
      add: { bar: '2' },
      del: ['foo'],
    });

    expect(anchor.getAttribute('href')).toBe(absolute(PROXY_RESPONSE));
    // Legacy relative responses still work, but persistence keeps the resolved
    // authority for later navigation and rebuilds.
    expect(anchor.getAttribute('data-tsclick')).toBe(absolute(PROXY_RESPONSE));
  });

  it('keeps literal plus and equals signs and decodes signed click values once', async () => {
    vi.useFakeTimers();
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      json: async () => ({ href: PROXY_RESPONSE }),
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const anchor = document.createElement('a');
    anchor.setAttribute('data-tsclick', FIRST_PARTY_CLICK);
    anchor.setAttribute('href', `${FIRST_PARTY_CLICK}&token=a+b==&encoded=%2B%20%3D%253D`);
    document.body.appendChild(anchor);

    await importCreativeModule();
    await vi.runAllTimersAsync();

    const payload = JSON.parse(fetchMock.mock.calls[0][1].body as string);
    expect(payload.add).toEqual({ token: 'a+b==', encoded: '+ =%3D' });
  });

  it('sends the persisted absolute tsclick on a second rebuild after a legacy response', async () => {
    // The server accepts both absolute and legacy root-relative signed clicks.
    vi.useFakeTimers();

    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      json: async () => ({ href: PROXY_RESPONSE }),
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    const anchor = document.createElement('a');
    anchor.setAttribute('data-tsclick', FIRST_PARTY_CLICK);
    anchor.setAttribute('href', FIRST_PARTY_CLICK);
    document.body.appendChild(anchor);

    await importCreativeModule();

    anchor.setAttribute('href', MUTATED_CLICK);
    await Promise.resolve();
    await vi.runAllTimersAsync();

    expect(anchor.getAttribute('data-tsclick')).toBe(absolute(PROXY_RESPONSE));

    // A second mutation now diffs against the rebuilt canonical click.
    anchor.setAttribute('href', 'https://example.com/landing?baz=3');
    await Promise.resolve();
    await vi.runAllTimersAsync();

    expect(fetchMock.mock.calls.length).toBeGreaterThan(1);
    const payloads = fetchMock.mock.calls.map(
      (call) => JSON.parse(call[1]?.body as string) as { tsclick: string }
    );
    expect(payloads[0].tsclick).toBe(FIRST_PARTY_CLICK);
    expect(payloads.some((payload) => payload.tsclick === absolute(PROXY_RESPONSE))).toBe(true);
  });

  it('skips the doomed POST and uses the GET fallback in an opaque origin', async () => {
    // A sandboxed srcdoc creative without `allow-same-origin` has origin
    // "null": its JSON POST preflights and fails, so the guard must go
    // straight to the GET navigation fallback instead of fetching.
    vi.useFakeTimers();

    const originDescriptor = Object.getOwnPropertyDescriptor(window, 'origin');
    Object.defineProperty(window, 'origin', { value: 'null', configurable: true });

    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      json: async () => ({ href: PROXY_RESPONSE }),
    });
    global.fetch = fetchMock as unknown as typeof fetch;

    try {
      const anchor = document.createElement('a');
      anchor.setAttribute('data-tsclick', FIRST_PARTY_CLICK);
      anchor.setAttribute('href', FIRST_PARTY_CLICK);
      document.body.appendChild(anchor);

      await importCreativeModule();

      anchor.setAttribute('href', MUTATED_CLICK);

      await Promise.resolve();
      await vi.runAllTimersAsync();

      expect(fetchMock).not.toHaveBeenCalled();
      const finalHref = anchor.getAttribute('href') ?? '';
      expect(finalHref.startsWith(REBUILD_PREFIX)).toBe(true);
      expect(finalHref).toContain('add=%7B%22bar%22%3A%222%22%7D');
      expect(finalHref).toContain('del=%5B%22foo%22%5D');
      // The fallback must never become the canonical click: data-tsclick is
      // what future mutation diffs compare against.
      expect(anchor.getAttribute('data-tsclick')).toBe(FIRST_PARTY_CLICK);
    } finally {
      if (originDescriptor) {
        Object.defineProperty(window, 'origin', originDescriptor);
      } else {
        delete (window as { origin?: string }).origin;
      }
    }
  });

  it('rebuilds a second mutation wave after an opaque-origin fallback', async () => {
    // Wave 1 replaces href with the GET fallback; the canonical signed click in
    // data-tsclick must survive so wave 2's mutation is still diffed and
    // rebuilt instead of being lost.
    vi.useFakeTimers();

    const originDescriptor = Object.getOwnPropertyDescriptor(window, 'origin');
    Object.defineProperty(window, 'origin', { value: 'null', configurable: true });
    global.fetch = undefined as unknown as typeof fetch;

    try {
      const anchor = document.createElement('a');
      anchor.setAttribute('data-tsclick', FIRST_PARTY_CLICK);
      anchor.setAttribute('href', FIRST_PARTY_CLICK);
      document.body.appendChild(anchor);

      await importCreativeModule();

      anchor.setAttribute('href', MUTATED_CLICK);
      await Promise.resolve();
      await vi.runAllTimersAsync();

      expect(anchor.getAttribute('data-tsclick')).toBe(FIRST_PARTY_CLICK);

      anchor.setAttribute('href', 'https://example.com/landing?baz=3');
      await Promise.resolve();
      await vi.runAllTimersAsync();

      const finalHref = anchor.getAttribute('href') ?? '';
      expect(finalHref.startsWith(REBUILD_PREFIX)).toBe(true);
      expect(finalHref).toContain('baz');
      expect(anchor.getAttribute('data-tsclick')).toBe(FIRST_PARTY_CLICK);
    } finally {
      if (originDescriptor) {
        Object.defineProperty(window, 'origin', originDescriptor);
      } else {
        delete (window as { origin?: string }).origin;
      }
    }
  });

  it('navigates the observer-repaired fallback, not the pre-mutation click', async () => {
    // Mutations made before any user interaction are repaired by the mutation
    // observer, which writes the GET fallback to href while keeping the
    // canonical signed click in data-tsclick. A later click must navigate the
    // repaired URL — canonicalizing the fallback against the canonical click
    // would fail the base comparison and silently navigate the original.
    vi.useFakeTimers();

    const originDescriptor = Object.getOwnPropertyDescriptor(window, 'origin');
    Object.defineProperty(window, 'origin', { value: 'null', configurable: true });
    global.fetch = undefined as unknown as typeof fetch;
    const openMock = vi.fn();
    const originalOpen = window.open;
    window.open = openMock as unknown as typeof window.open;

    try {
      const anchor = document.createElement('a');
      anchor.setAttribute('data-tsclick', FIRST_PARTY_CLICK);
      anchor.setAttribute('href', FIRST_PARTY_CLICK);
      // Force the middle-click branch so navigation lands in window.open,
      // which jsdom can observe.
      anchor.setAttribute('target', '_blank');
      document.body.appendChild(anchor);

      await importCreativeModule();

      // Wave 1: creative mutates the link, observer repairs it.
      anchor.setAttribute('href', MUTATED_CLICK);
      await Promise.resolve();
      await vi.runAllTimersAsync();

      const repaired = anchor.getAttribute('href') ?? '';
      expect(repaired.startsWith(REBUILD_PREFIX)).toBe(true);

      // Now the user clicks.
      anchor.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
      await Promise.resolve();
      await vi.runAllTimersAsync();

      expect(openMock).toHaveBeenCalled();
      const navigated = String(openMock.mock.calls[0][0]);
      expect(navigated.startsWith(REBUILD_PREFIX)).toBe(true);
      expect(navigated).toContain('add=%7B%22bar%22%3A%222%22%7D');
      expect(navigated).not.toBe(absolute(FIRST_PARTY_CLICK));
    } finally {
      window.open = originalOpen;
      if (originDescriptor) {
        Object.defineProperty(window, 'origin', originDescriptor);
      } else {
        delete (window as { origin?: string }).origin;
      }
    }
  });

  it('navigates an over-long rebuild through a form POST instead of a GET URL', async () => {
    // Fastly rejects request URLs over 8192 bytes before the handler runs, and
    // a signed click with many tracking params exceeds that once nested in
    // another query string. A form body has no such bound, and a submission is
    // a navigation — so it is not blocked by CORS from the opaque origin.
    vi.useFakeTimers();

    const originDescriptor = Object.getOwnPropertyDescriptor(window, 'origin');
    Object.defineProperty(window, 'origin', { value: 'null', configurable: true });
    global.fetch = undefined as unknown as typeof fetch;

    const submits: HTMLFormElement[] = [];
    const originalSubmit = HTMLFormElement.prototype.submit;
    HTMLFormElement.prototype.submit = function patched(this: HTMLFormElement) {
      submits.push(this);
    };

    try {
      // A signed click long enough that the nested rebuild URL crosses the cap.
      const filler = 'a'.repeat(6800);
      const longClick = `/first-party/click?tsurl=https%3A%2F%2Fexample.com%2Flanding&foo=1&pad=${filler}&tstoken=token123`;
      const anchor = document.createElement('a');
      anchor.setAttribute('data-tsclick', longClick);
      anchor.setAttribute('href', longClick);
      document.body.appendChild(anchor);

      await importCreativeModule();

      anchor.setAttribute('href', `https://example.com/landing?pad=${filler}&bar=2`);
      await Promise.resolve();
      await vi.runAllTimersAsync();

      anchor.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
      await Promise.resolve();
      await vi.runAllTimersAsync();

      expect(submits.length).toBeGreaterThan(0);
      const form = submits[0];
      expect(form.method.toLowerCase()).toBe('post');
      expect(form.action).toContain('/first-party/proxy-rebuild');
      const tsclick = form.querySelector('input[name="tsclick"]') as HTMLInputElement | null;
      expect(tsclick?.value).toBe(longClick);
      const add = form.querySelector('input[name="add"]') as HTMLInputElement | null;
      expect(add?.value).toContain('bar');
    } finally {
      HTMLFormElement.prototype.submit = originalSubmit;
      if (originDescriptor) {
        Object.defineProperty(window, 'origin', originDescriptor);
      } else {
        delete (window as { origin?: string }).origin;
      }
    }
  });

  describe('navigation targets', () => {
    let openMock: ReturnType<typeof vi.fn>;

    beforeEach(() => {
      vi.useFakeTimers();
      // A fresh document per test: every import installs another click guard,
      // and guards left on a shared document would navigate the same click again.
      vi.stubGlobal('document', document.implementation.createHTMLDocument('creative'));
      global.fetch = undefined as unknown as typeof fetch;
      openMock = vi.fn(() => window);
      vi.spyOn(window, 'open').mockImplementation(openMock as unknown as typeof window.open);
    });

    afterEach(() => {
      vi.restoreAllMocks();
      vi.unstubAllGlobals();
    });

    function addBaseTarget(target: string): void {
      const base = document.createElement('base');
      base.setAttribute('target', target);
      document.head.appendChild(base);
    }

    function guardedAnchor(target?: string, click = FIRST_PARTY_CLICK): HTMLAnchorElement {
      const anchor = document.createElement('a');
      anchor.setAttribute('data-tsclick', click);
      anchor.setAttribute('href', click);
      if (target !== undefined) anchor.setAttribute('target', target);
      document.body.appendChild(anchor);
      return anchor;
    }

    // Browsers send `auxclick`, not `click`, for any button but the primary one.
    async function clickAndSettle(
      anchor: HTMLAnchorElement,
      init: MouseEventInit = {}
    ): Promise<void> {
      const type = init.button ? 'auxclick' : 'click';
      anchor.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, ...init }));
      await Promise.resolve();
      await vi.runAllTimersAsync();
    }

    it.each([
      ['anchor _top', '_top', undefined, undefined, false, '_top', undefined],
      ['anchor _parent', '_parent', undefined, undefined, false, '_parent', undefined],
      ['mixed-case _TOP', '_TOP', undefined, undefined, false, '_top', undefined],
      ['named target', 'AdFrame', undefined, undefined, false, 'AdFrame', undefined],
      [
        'named target with rel=noopener',
        'AdFrame',
        undefined,
        'noopener',
        false,
        'AdFrame',
        'noopener',
      ],
      [
        'named target with rel=noreferrer',
        'AdFrame',
        undefined,
        'NoReferrer external',
        false,
        'AdFrame',
        'noopener,noreferrer',
      ],
      ['_top ignores rel=noopener', '_top', undefined, 'noopener', false, '_top', undefined],
      [
        '_parent ignores rel=noopener',
        '_parent',
        undefined,
        'noopener',
        false,
        '_parent',
        undefined,
      ],
      [
        'named target with unrelated rel',
        'AdFrame',
        undefined,
        'external',
        false,
        'AdFrame',
        undefined,
      ],
      ['<base target="_top">', undefined, '_top', undefined, false, '_top', undefined],
      [
        'anchor overrides <base target>',
        '_blank',
        '_top',
        undefined,
        false,
        '_blank',
        'noopener,noreferrer',
      ],
      [
        'middle click on _top opens _blank',
        '_top',
        '_top',
        undefined,
        true,
        '_blank',
        'noopener,noreferrer',
      ],
    ])(
      'navigates %s',
      async (_label, anchorTarget, baseTarget, rel, middle, expectedTarget, expectedFeatures) => {
        if (baseTarget !== undefined) addBaseTarget(baseTarget);
        const anchor = guardedAnchor(anchorTarget);
        if (rel !== undefined) anchor.setAttribute('rel', rel);
        await importCreativeModule();

        await clickAndSettle(anchor, middle ? { button: 1 } : {});

        expect(openMock).toHaveBeenCalledTimes(1);
        if (expectedFeatures) {
          expect(openMock).toHaveBeenCalledWith(
            absolute(FIRST_PARTY_CLICK),
            expectedTarget,
            expectedFeatures
          );
        } else {
          expect(openMock).toHaveBeenCalledWith(absolute(FIRST_PARTY_CLICK), expectedTarget);
        }
      }
    );

    it.each([
      ['Ctrl', '_top', { ctrlKey: true }],
      ['Cmd', '_top', { metaKey: true }],
      ['Shift', '_top', { shiftKey: true }],
      ['Ctrl', 'AdFrame', { ctrlKey: true }],
      ['Ctrl', undefined, { ctrlKey: true }],
    ])('opens a new tab for a %s click on target %s', async (_key, anchorTarget, init) => {
      const anchor = guardedAnchor(anchorTarget);
      await importCreativeModule();

      await clickAndSettle(anchor, init);

      expect(openMock).toHaveBeenCalledTimes(1);
      expect(openMock).toHaveBeenCalledWith(
        absolute(FIRST_PARTY_CLICK),
        '_blank',
        'noopener,noreferrer'
      );
    });

    it.each([
      ['no target', undefined, undefined],
      ['an empty anchor target over <base target>', '', '_top'],
      ['anchor _self over <base target>', '_self', '_top'],
    ])('navigates the frame itself for %s', async (_label, anchorTarget, baseTarget) => {
      const expected = absolute(FIRST_PARTY_CLICK);
      const frameLocation = { href: location.href, origin: location.origin };
      vi.stubGlobal('location', frameLocation);
      if (baseTarget !== undefined) addBaseTarget(baseTarget);
      const anchor = guardedAnchor(anchorTarget);
      await importCreativeModule();

      await clickAndSettle(anchor);

      expect(frameLocation.href).toBe(expected);
      expect(openMock).not.toHaveBeenCalled();
    });

    it.each([
      ['blocked (returns null)', () => null],
      [
        'throws SecurityError',
        () => {
          throw new DOMException('blocked', 'SecurityError');
        },
      ],
    ])('does not navigate twice when window.open %s', async (_label, impl) => {
      openMock.mockImplementation(impl);
      const anchor = guardedAnchor('_top');
      await importCreativeModule();

      await clickAndSettle(anchor);

      expect(openMock).toHaveBeenCalledTimes(1);
    });

    it.each([
      ['<base target="_top">', undefined, '_top', '_top', undefined, null],
      [
        'a _blank anchor without rel',
        '_blank',
        undefined,
        '_blank',
        undefined,
        'noopener noreferrer',
      ],
      ['a named anchor target', 'AdFrame', undefined, 'AdFrame', undefined, null],
      [
        'a named target with rel="noopener"',
        'AdFrame',
        undefined,
        'AdFrame',
        'noopener',
        'noopener',
      ],
      [
        'a named target with rel="noreferrer"',
        'AdFrame',
        undefined,
        'AdFrame',
        'NoReferrer',
        'noopener noreferrer',
      ],
      ['_top with rel="noopener"', '_top', undefined, '_top', 'noopener', null],
      ['a mixed-case keyword', '_Parent', undefined, '_parent', undefined, null],
      [
        'a new tab for a middle click on _top',
        '_top',
        undefined,
        '_blank',
        undefined,
        'noopener noreferrer',
        { button: 1 },
      ],
      [
        'a new tab for a Ctrl click on _top',
        '_top',
        undefined,
        '_blank',
        undefined,
        'noopener noreferrer',
        { ctrlKey: true },
      ],
    ])(
      'submits an over-long rebuild form to %s',
      async (_label, anchorTarget, baseTarget, expected, rel, expectedRel, init = {}) => {
        const originDescriptor = Object.getOwnPropertyDescriptor(window, 'origin');
        Object.defineProperty(window, 'origin', { value: 'null', configurable: true });
        const submits: HTMLFormElement[] = [];
        vi.spyOn(HTMLFormElement.prototype, 'submit').mockImplementation(function patched(
          this: HTMLFormElement
        ) {
          submits.push(this);
        });

        try {
          if (baseTarget) addBaseTarget(baseTarget);
          const filler = 'a'.repeat(6800);
          const longClick = `/first-party/click?tsurl=https%3A%2F%2Fexample.com%2Flanding&foo=1&pad=${filler}&tstoken=token123`;
          const anchor = guardedAnchor(anchorTarget, longClick);
          if (rel) anchor.setAttribute('rel', rel);
          await importCreativeModule();

          anchor.setAttribute('href', `https://example.com/landing?pad=${filler}&bar=2`);
          await Promise.resolve();
          await vi.runAllTimersAsync();
          await clickAndSettle(anchor, init);

          expect(submits).toHaveLength(1);
          expect(submits[0].target).toBe(expected);
          expect(submits[0].getAttribute('rel')).toBe(expectedRel);
          expect(openMock).not.toHaveBeenCalled();
        } finally {
          if (originDescriptor) {
            Object.defineProperty(window, 'origin', originDescriptor);
          } else {
            delete (window as { origin?: string }).origin;
          }
        }
      }
    );
  });

  it('refuses to navigate to or persist non-http(s) URLs', async () => {
    // The guard reads creative-controlled attributes; a javascript: value must
    // never reach location.href or an href write.
    vi.useFakeTimers();
    global.fetch = undefined as unknown as typeof fetch;

    const anchor = document.createElement('a');
    anchor.setAttribute('data-tsclick', 'javascript:evil()');
    anchor.setAttribute('href', 'javascript:evil()');
    document.body.appendChild(anchor);

    await importCreativeModule();

    anchor.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
    await Promise.resolve();
    await vi.runAllTimersAsync();

    expect(anchor.getAttribute('href')).toBe('javascript:evil()');
    // jsdom throws on real navigation, so reaching this point without an
    // unhandled navigation error is the assertion that location.href was
    // never assigned the javascript: URL.
  });
});
