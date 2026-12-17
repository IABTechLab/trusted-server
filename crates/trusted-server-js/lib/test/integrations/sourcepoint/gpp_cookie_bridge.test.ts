import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { GppWindow } from '../../../src/shared/gpp_capture';
import { cmp, ready } from '../../helpers/gpp_cmp';

describe('Sourcepoint GPP cookie bridge', () => {
  const target = window as GppWindow;
  let module: typeof import('../../../src/integrations/sourcepoint');
  let previousFetch: PropertyDescriptor | undefined;
  let fetchMock: ReturnType<typeof vi.fn<typeof window.fetch>>;

  function clearCookies(): void {
    for (const cookie of document.cookie.split(';')) {
      document.cookie = `${cookie.trim().split('=')[0]}=; Path=/; Max-Age=0`;
    }
  }

  function cookie(name: string): string | undefined {
    return document.cookie
      .split('; ')
      .find((value) => value.startsWith(`${name}=`))
      ?.slice(name.length + 1);
  }

  function postedSnapshots(): unknown[] {
    return fetchMock.mock.calls.map(([, init]) => JSON.parse(init!.body as string));
  }

  beforeEach(() => {
    vi.resetModules();
    localStorage.clear();
    clearCookies();
    delete target.__gpp;
    previousFetch = Object.getOwnPropertyDescriptor(window, 'fetch');
    fetchMock = vi
      .fn<typeof window.fetch>()
      .mockResolvedValue({ status: 204, body: null } as Response);
    Object.defineProperty(window, 'fetch', { configurable: true, value: fetchMock });
    Object.assign(window, { __tsjs_sourcepoint: { rewriteSdk: false, syncConsent: true } });
  });

  afterEach(() => {
    module?.disposeSourcepointConsentMirror();
    delete target.__gpp;
    Reflect.deleteProperty(window, '__tsjs_sourcepoint');
    if (previousFetch) Object.defineProperty(window, 'fetch', previousFetch);
    else Reflect.deleteProperty(window, 'fetch');
    localStorage.clear();
    clearCookies();
    vi.useRealTimers();
  });

  it('recovers the same custom-accessor API on resource load without replacing the publisher getter', async () => {
    let available = false;
    const vendor = cmp(ready('synthetic-recovered-gpp'));
    const api: typeof vendor.api = (...args) => {
      if (!available) throw new Error('synthetic CMP not initialized');
      return vendor.api(...args);
    };
    const getter = () => api;
    Object.defineProperty(target, '__gpp', { configurable: true, get: getter });
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp')).toBeUndefined();
    available = true;
    document.dispatchEvent(new Event('load'));
    expect(Object.getOwnPropertyDescriptor(target, '__gpp')?.get).toBe(getter);
    expect(cookie('__gpp')).toBe('synthetic-recovered-gpp');
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-recovered-gpp', applicableSections: [7] },
    ]);
    expect(vendor.listeners.size).toBe(1);
  });

  it('uses the ready API rather than another property’s stale localStorage record', async () => {
    localStorage.setItem(
      '_sp_user_consent_old',
      JSON.stringify({ gppData: { gppString: 'synthetic-stale-gpp', applicableSections: [8] } })
    );
    target.__gpp = cmp(ready('synthetic-current-gpp')).api;
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp')).toBe('synthetic-current-gpp');
    expect(cookie('__gpp_sid')).toBe('7');
  });

  it('keeps the API mirror when the __gpp accessor starts throwing', async () => {
    target.__gpp = cmp(ready('synthetic-current-gpp')).api;
    module = await import('../../../src/integrations/sourcepoint');
    localStorage.setItem(
      '_sp_user_consent_old',
      JSON.stringify({ gppData: { gppString: 'synthetic-stale-gpp', applicableSections: [8] } })
    );
    Object.defineProperty(target, '__gpp', {
      configurable: true,
      get() {
        throw new Error('synthetic unreadable accessor');
      },
    });

    expect(() => module.mirrorSourcepointConsent(), 'should not throw').not.toThrow();
    expect(cookie('__gpp'), 'should keep the API reading').toBe('synthetic-current-gpp');
    expect(cookie('__gpp_sid'), 'should keep the API sections').toBe('7');
    expect(postedSnapshots(), 'should post nothing new').toEqual([
      { gppString: 'synthetic-current-gpp', applicableSections: [7] },
    ]);
  });

  it('writes actual restrictive updates immediately in the same tab', async () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    module = await import('../../../src/integrations/sourcepoint');
    vendor.change(ready('synthetic-gpp-opt-out', [7, 22]));
    expect(cookie('__gpp')).toBe('synthetic-gpp-opt-out');
    expect(cookie('__gpp_sid')).toBe('7,22');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(
      fetchMock.mock.calls.map(([, init]) => JSON.parse(init!.body as string).gppString)
    ).toEqual(['synthetic-gpp-allow', 'synthetic-gpp-opt-out']);
  });

  it('does not fall back to a stale grant while the GPP API is not ready', async () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    module = await import('../../../src/integrations/sourcepoint');
    localStorage.setItem(
      '_sp_user_consent_old',
      JSON.stringify({ gppData: { gppString: 'synthetic-stale-gpp', applicableSections: [7] } })
    );
    vendor.change({ ...ready(), signalStatus: 'not ready' });
    window.dispatchEvent(new Event('focus'));
    expect(cookie('__gpp')).toBe('synthetic-gpp-allow');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-gpp-allow', applicableSections: [7] },
    ]);
  });

  it('does not fall back to localStorage when the GPP API starts unready', async () => {
    localStorage.setItem(
      '_sp_user_consent_old',
      JSON.stringify({ gppData: { gppString: 'synthetic-stale-gpp', applicableSections: [7] } })
    );
    target.__gpp = cmp({ ...ready(), signalStatus: 'not ready' }).api;
    module = await import('../../../src/integrations/sourcepoint');
    window.dispatchEvent(new Event('focus'));
    expect(cookie('__gpp')).toBeUndefined();
    expect(cookie('_ts_gpp_src')).toBeUndefined();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('mirrors a ready string without usable sections and lets the server use its header', async () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    module = await import('../../../src/integrations/sourcepoint');
    vendor.change(ready('synthetic-gpp-opt-out', []));
    expect(cookie('__gpp')).toBe('synthetic-gpp-opt-out');
    expect(cookie('__gpp_sid')).toBeUndefined();
    expect(postedSnapshots().at(-1)).toEqual({
      gppString: 'synthetic-gpp-opt-out',
      applicableSections: [],
    });
  });

  it('clears Sourcepoint cookies and posts null when a ready CMP drops GPP data without falling back', async () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    module = await import('../../../src/integrations/sourcepoint');
    localStorage.setItem(
      '_sp_user_consent_old',
      JSON.stringify({ gppData: { gppString: 'synthetic-stale-gpp', applicableSections: [7] } })
    );
    vendor.change(ready('', []));
    expect(cookie('__gpp')).toBeUndefined();
    expect(cookie('__gpp_sid')).toBeUndefined();
    expect(cookie('_ts_gpp_src')).toBeUndefined();
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-gpp-allow', applicableSections: [7] },
      { gppString: null, applicableSections: [] },
    ]);
    window.dispatchEvent(new Event('focus'));
    expect(cookie('__gpp')).toBeUndefined();
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-gpp-allow', applicableSections: [7] },
      { gppString: null, applicableSections: [] },
    ]);
  });

  it('preserves a mirrored opt-out across the inline GPP stub and deduplicates the ready snapshot', async () => {
    localStorage.setItem(
      '_sp_user_consent_36026',
      JSON.stringify({
        gppData: { gppString: 'synthetic-gpp-opt-out', applicableSections: [7] },
      })
    );
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp')).toBe('synthetic-gpp-opt-out');
    expect(cookie('__gpp_sid')).toBe('7');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-gpp-opt-out', applicableSections: [7] },
    ]);

    target.__gpp = (command, callback) => {
      if (command === 'ping') {
        callback(
          { ...ready('synthetic-gpp-opt-out', [7]), cmpStatus: 'stub', signalStatus: 'not ready' },
          true
        );
      } else if (command === 'addEventListener') {
        callback({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
      }
    };
    expect(cookie('__gpp')).toBe('synthetic-gpp-opt-out');
    expect(cookie('__gpp_sid')).toBe('7');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-gpp-opt-out', applicableSections: [7] },
    ]);

    target.__gpp = cmp(ready('synthetic-gpp-opt-out', [7])).api;
    expect(cookie('__gpp')).toBe('synthetic-gpp-opt-out');
    expect(cookie('__gpp_sid')).toBe('7');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-gpp-opt-out', applicableSections: [7] },
    ]);
  });

  it('keeps existing Sourcepoint cookies and posts no null snapshot while listener registration is pending', async () => {
    document.cookie = '__gpp=synthetic-gpp-existing; Path=/';
    document.cookie = '__gpp_sid=7; Path=/';
    document.cookie = '_ts_gpp_src=sp; Path=/';
    let listener: Callback | undefined;
    target.__gpp = (command, callback) => {
      if (command === 'ping') callback(ready('synthetic-gpp-existing', [7]), true);
      if (command === 'addEventListener') listener = callback;
    };
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp')).toBe('synthetic-gpp-existing');
    expect(cookie('__gpp_sid')).toBe('7');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(fetchMock).not.toHaveBeenCalled();

    listener!({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
    expect(cookie('__gpp')).toBe('synthetic-gpp-existing');
    expect(cookie('__gpp_sid')).toBe('7');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    // The page request already carried this mirror, so the unchanged ready
    // snapshot is not re-sent.
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('keeps existing Sourcepoint cookies and posts no null snapshot on a synchronous 1.1 ping return', async () => {
    document.cookie = '__gpp=synthetic-gpp-existing; Path=/';
    document.cookie = '__gpp_sid=7; Path=/';
    document.cookie = '_ts_gpp_src=sp; Path=/';
    target.__gpp = (command) => {
      if (command === 'ping') {
        return {
          ...ready('synthetic-gpp-existing', [7]),
          cmpStatus: 'stub',
          signalStatus: 'not ready',
        };
      }
      if (command === 'addEventListener') {
        return { eventName: 'listenerRegistered', listenerId: 1, data: true };
      }
    };
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp')).toBe('synthetic-gpp-existing');
    expect(cookie('__gpp_sid')).toBe('7');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(fetchMock).not.toHaveBeenCalled();

    target.__gpp = cmp(ready('synthetic-gpp-existing', [7])).api;
    expect(cookie('__gpp')).toBe('synthetic-gpp-existing');
    expect(cookie('__gpp_sid')).toBe('7');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('does not re-post an unchanged mirror on a later page view', async () => {
    document.cookie = '__gpp=synthetic-gpp-allow; Path=/';
    document.cookie = '__gpp_sid=7; Path=/';
    document.cookie = '_ts_gpp_src=sp; Path=/';
    target.__gpp = cmp().api;
    module = await import('../../../src/integrations/sourcepoint');
    window.dispatchEvent(new Event('focus'));
    expect(cookie('__gpp')).toBe('synthetic-gpp-allow');
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('does not re-post an unchanged localStorage mirror on a later page view', async () => {
    document.cookie = '__gpp=synthetic-gpp-allow; Path=/';
    document.cookie = '__gpp_sid=7; Path=/';
    document.cookie = '_ts_gpp_src=sp; Path=/';
    localStorage.setItem(
      '_sp_user_consent_fixture',
      JSON.stringify({ gppData: { gppString: 'synthetic-gpp-allow', applicableSections: [7] } })
    );
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp')).toBe('synthetic-gpp-allow');
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('posts a decision that differs from the mirror the page request carried', async () => {
    document.cookie = '__gpp=synthetic-gpp-allow; Path=/';
    document.cookie = '__gpp_sid=7; Path=/';
    document.cookie = '_ts_gpp_src=sp; Path=/';
    target.__gpp = cmp(ready('synthetic-gpp-allow', [7, 22])).api;
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp_sid')).toBe('7,22');
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-gpp-allow', applicableSections: [7, 22] },
    ]);
  });

  it('retries an unconfirmed change on a later focus even though the mirror matches', async () => {
    document.cookie = '__gpp=synthetic-gpp-allow; Path=/';
    document.cookie = '__gpp_sid=7; Path=/';
    document.cookie = '_ts_gpp_src=sp; Path=/';
    fetchMock.mockResolvedValueOnce({ status: 503, body: null } as Response);
    const vendor = cmp();
    target.__gpp = vendor.api;
    module = await import('../../../src/integrations/sourcepoint');
    vendor.change(ready('synthetic-gpp-opt-out', [7]));
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
    await Promise.resolve();
    window.dispatchEvent(new Event('focus'));
    expect(cookie('__gpp')).toBe('synthetic-gpp-opt-out');
    expect(postedSnapshots()).toEqual([
      { gppString: 'synthetic-gpp-opt-out', applicableSections: [7] },
      { gppString: 'synthetic-gpp-opt-out', applicableSections: [7] },
    ]);
  });

  it('clears existing Sourcepoint cookies and posts null when a ready CMP starts with no GPP data', async () => {
    document.cookie = '__gpp=synthetic-gpp-existing; Path=/';
    document.cookie = '__gpp_sid=7; Path=/';
    document.cookie = '_ts_gpp_src=sp; Path=/';
    target.__gpp = cmp(ready('', [])).api;
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp')).toBeUndefined();
    expect(cookie('__gpp_sid')).toBeUndefined();
    expect(cookie('_ts_gpp_src')).toBeUndefined();
    expect(postedSnapshots()).toEqual([{ gppString: null, applicableSections: [] }]);
  });

  it('preserves another writer’s cookies on ready and unavailable events', async () => {
    document.cookie = '__gpp=synthetic-other-cmp; Path=/';
    document.cookie = '__gpp_sid=2; Path=/';
    const vendor = cmp();
    target.__gpp = vendor.api;
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('__gpp')).toBe('synthetic-other-cmp');
    vendor.change(ready('', []));
    expect(cookie('__gpp')).toBe('synthetic-other-cmp');
    expect(cookie('__gpp_sid')).toBe('2');
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("does not claim another writer's identical GPP cookie", async () => {
    document.cookie = '__gpp=synthetic-gpp-allow; Path=/';
    document.cookie = '__gpp_sid=2; Path=/';
    target.__gpp = cmp().api;
    module = await import('../../../src/integrations/sourcepoint');
    expect(cookie('_ts_gpp_src')).toBeUndefined();
    expect(cookie('__gpp_sid')).toBe('2');
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('contains blocked localStorage without breaking publisher scripts', async () => {
    vi.useFakeTimers();
    const storage = vi.spyOn(window, 'localStorage', 'get').mockImplementation(() => {
      throw new DOMException('Synthetic blocked storage', 'SecurityError');
    });
    try {
      module = await import('../../../src/integrations/sourcepoint');
      expect(() => window.dispatchEvent(new Event('focus'))).not.toThrow();
      expect(() => vi.advanceTimersByTime(600)).not.toThrow();
      expect(fetchMock).not.toHaveBeenCalled();
    } finally {
      storage.mockRestore();
    }
  });

  it('removes a pending DOM-ready legacy retry when disposed', async () => {
    vi.useFakeTimers();
    const loading = vi.spyOn(document, 'readyState', 'get').mockReturnValue('loading');
    try {
      module = await import('../../../src/integrations/sourcepoint');
      module.disposeSourcepointConsentMirror();
      localStorage.setItem(
        '_sp_user_consent_fixture',
        JSON.stringify({
          gppData: { gppString: 'synthetic-after-stop', applicableSections: [7] },
        })
      );
      document.dispatchEvent(new Event('DOMContentLoaded'));
      vi.runAllTimers();
      expect(cookie('__gpp')).toBeUndefined();
      expect(fetchMock).not.toHaveBeenCalled();
    } finally {
      loading.mockRestore();
    }
  });

  it('mirrors cookies without posting when the deployment cannot sync consent', async () => {
    Object.assign(window, { __tsjs_sourcepoint: { rewriteSdk: false } });
    const vendor = cmp();
    target.__gpp = vendor.api;
    module = await import('../../../src/integrations/sourcepoint');
    vendor.change(ready('synthetic-gpp-opt-out', [7]));
    window.dispatchEvent(new Event('focus'));
    expect(cookie('__gpp')).toBe('synthetic-gpp-opt-out');
    expect(cookie('_ts_gpp_src')).toBe('sp');
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('captures a late GPP publication after the legacy startup retry expired', async () => {
    vi.useFakeTimers();
    module = await import('../../../src/integrations/sourcepoint');
    vi.advanceTimersByTime(5_000);
    target.__gpp = cmp().api;
    expect(cookie('__gpp')).toBe('synthetic-gpp-allow');
    expect(cookie('__gpp_sid')).toBe('7');
  });
});
