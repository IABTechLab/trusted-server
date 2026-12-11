import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import contract from '../../fixtures/ec-route-contract.json';
import { cmp as gppCmp, ready } from '../../helpers/gpp_cmp';
import { GppConsentCapture, type GppWindow } from '../../../src/shared/gpp_capture';

const page = window as unknown as Record<string, unknown>;
const mirrorName = '__Host-ts-eids-mirror';
const routeId = { source: 'route.example', uids: [{ id: 'route-id', atype: 1 }] };
const sharedId = { source: 'pubcid.org', uids: [{ id: 'shared-id', atype: 1 }] };
const granted = {
  gdprApplies: true,
  eventStatus: 'tcloaded',
  tcString: 'CPa.AA',
  purpose: { consents: { 1: true, 4: true } },
  vendor: { consents: { 755: true } },
};

type TcfCallback = (data: unknown, success: boolean) => void;

function setMirror(eids: unknown): void {
  document.cookie = `${mirrorName}=${Buffer.from(JSON.stringify({ v: 1, eids })).toString('base64url')}; Path=/; Secure`;
}
function cookieValue(name: string): string | undefined {
  return document.cookie
    .split('; ')
    .find((part) => part.startsWith(`${name}=`))
    ?.slice(name.length + 1);
}
function clearCookies(): void {
  for (const name of [
    mirrorName,
    'euconsent-v2',
    'ts-eids',
    '_pubcid_optout',
    '_ts_pubcid_optout_src',
  ]) {
    document.cookie = `${name}=; Path=/; Secure; Max-Age=0`;
  }
}

function mockPrebid() {
  type Request = Record<string, unknown>;
  const hooks: Array<(next: (options: Request) => void, options: Request) => void> = [];
  // Prebid runs `requestBids.before` hooks on the admitted request, so the
  // identity mirror merges into the options the delegate receives.
  const requestBids = Object.assign(
    vi.fn(function (this: unknown, options: Request = {}) {
      const invoke = (index: number, request: Request): void => {
        if (hooks[index]) hooks[index]((next) => invoke(index + 1, next), request);
      };
      invoke(0, options);
      return Promise.resolve();
    }),
    {
      before: (hook: (next: (options: Request) => void, options: Request) => void) =>
        hooks.push(hook),
    }
  );
  return {
    registerBidAdapter: vi.fn(),
    requestBids,
    processQueue: vi.fn(),
    removeAdUnit: vi.fn(),
    onEvent: vi.fn(),
    setConfig: vi.fn(),
    getConfig: vi.fn((_key?: string): unknown => undefined),
    getUserIdsAsEids: vi.fn(() => []),
    adUnits: [] as unknown[],
    que: [],
  };
}

function tcfCmp() {
  const listeners: TcfCallback[] = [];
  const api = vi.fn((command: string, _version: number, callback: TcfCallback) => {
    if (command === 'addEventListener') listeners.push(callback);
  });
  return {
    api,
    emit: (data: Record<string, unknown>) =>
      listeners.forEach((listener, index) => listener({ ...data, listenerId: index }, true)),
  };
}

interface Pending {
  body: string;
  resolve: (response: Response) => void;
}

async function settle(): Promise<void> {
  for (let i = 0; i < 5; i++) await Promise.resolve();
  await vi.advanceTimersByTimeAsync(0);
}

let prebid: ReturnType<typeof mockPrebid>;
let original: ReturnType<typeof mockPrebid>['requestBids'];
let calls: Pending[];

async function install(config: Record<string, unknown>): Promise<void> {
  page.__tsjs_prebid = config;
  const module = await import('../../../src/integrations/prebid/index');
  module.installPrebidNpm();
}

function lastAuctionEids(): unknown {
  const options = original.mock.calls.at(-1)?.[0] as
    | { ortb2?: { user?: { ext?: { eids?: unknown } } } }
    | undefined;
  return options?.ortb2?.user?.ext?.eids;
}

beforeEach(() => {
  vi.resetModules();
  vi.spyOn(document, 'addEventListener');
  vi.spyOn(window, 'addEventListener');
  vi.useFakeTimers();
  clearCookies();
  localStorage.clear();
  delete page.__tsjsPrebidShimInstalled;
  delete page.__tcfapi;
  delete page.__gpp;
  prebid = mockPrebid();
  original = prebid.requestBids;
  page.pbjs = prebid;
  page.googletag = {
    cmd: { push: (fn: () => void) => fn() },
    pubads: () => ({ refresh: vi.fn() }),
  };
  calls = [];
  vi.spyOn(window, 'fetch').mockImplementation(
    (_input: RequestInfo | URL, init?: RequestInit) =>
      new Promise<Response>((resolve) => calls.push({ body: init!.body as string, resolve }))
  );
});
afterEach(() => {
  window.dispatchEvent(new PageTransitionEvent('pagehide'));
  clearCookies();
  localStorage.clear();
  delete page.__tsjs_prebid;
  delete page.__tcfapi;
  delete page.__gpp;
  delete page.googletag;
  for (const target of [document, window]) {
    for (const [name, listener, options] of vi.mocked(target.addEventListener).mock.calls) {
      target.removeEventListener(name, listener, options);
    }
  }
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe('SharedID companion refresh after the CMP reports', () => {
  it('waits for a late CMP and retries an unconfirmed GET after reconciliation', async () => {
    await install({ mode: 'identity', sharedIdHashRoute: '/_ts/api/v1/ec' });
    expect(window.fetch).not.toHaveBeenCalled();
    const cmp = tcfCmp();
    page.__tcfapi = cmp.api;
    document.dispatchEvent(new Event('visibilitychange'));
    cmp.emit({ gdprApplies: false });
    expect(vi.mocked(window.fetch).mock.calls[0][1]?.headers).toEqual({ 'X-TS-Prebid-TCF': '0' });
    calls[0].resolve(new Response(null, { status: 204 }));
    await settle();
    document.dispatchEvent(new Event('ts-sourcepoint-consent-confirmed'));
    expect(calls).toHaveLength(2);
    cmp.emit({ gdprApplies: false, tcString: '' });
    calls[1].resolve(new Response(null, { status: 204 }));
    await settle();
    expect(vi.mocked(window.fetch).mock.calls[2][1]?.headers).toEqual({ 'X-TS-Prebid-TCF': '0:' });
    page.__tcfapi = tcfCmp().api;
    window.dispatchEvent(new Event('pageshow'));
    calls[2].resolve(new Response(null, { status: 204 }));
    await settle();
    expect(calls).toHaveLength(3);
  });

  it.each([true, false])(
    'uses the publisher static TCF configuration (namespaced=%s)',
    async (namespaced) => {
      const cmp = tcfCmp();
      page.__tcfapi = cmp.api;
      const config = {
        cmpApi: 'static',
        consentData: { getTCData: { gdprApplies: false, tcString: 'CPa.AA' } },
      };
      prebid.getConfig.mockImplementation((key) =>
        key === 'consentManagement' ? (namespaced ? { gdpr: config } : config) : undefined
      );
      await install({ mode: 'identity', sharedIdHashRoute: '/_ts/api/v1/ec' });
      cmp.emit(granted);
      expect(window.fetch).toHaveBeenCalledTimes(1);
      expect(vi.mocked(window.fetch).mock.calls[0][1]?.headers).toEqual({
        'X-TS-Prebid-TCF': '0:CPa.AA',
      });
    }
  );

  it('keeps the TCF observation actually used for bidding across page rediscovery', async () => {
    prebid.getConfig.mockImplementation((key) =>
      key === 'consentManagement'
        ? { gdpr: { cmpApi: 'static', consentData: { gdprApplies: false, tcString: 'CPa.AA' } } }
        : undefined
    );
    await install({ mode: 'identity', sharedIdHashRoute: '/_ts/api/v1/ec' });
    calls[0].resolve(
      new Response(null, { status: 204, headers: { 'X-TS-Prebid-Hash': 'confirmed' } })
    );
    await settle();
    const events = prebid.onEvent.mock.calls as unknown as [string, (request: unknown) => void][];
    for (const [name, callback] of events) {
      if (name === 'bidRequested')
        callback({ gdprConsent: { gdprApplies: true, consentString: 'CPa.AA' } });
    }
    expect(vi.mocked(window.fetch).mock.calls[1][1]?.headers).toEqual({
      'X-TS-Prebid-TCF': '1:CPa.AA',
    });
    calls[1].resolve(
      new Response(null, { status: 204, headers: { 'X-TS-Prebid-Hash': 'confirmed' } })
    );
    await settle();
    document.dispatchEvent(new Event('visibilitychange'));
    expect(calls).toHaveLength(2);
  });

  it('defers an enabled TCF handler when its timeout exposes no GDPR metadata', async () => {
    prebid.getConfig.mockImplementation((key) =>
      key === 'consentManagement' ? { gdpr: { cmpApi: 'iab' } } : undefined
    );
    Object.assign(prebid, {
      installedModules: ['consentManagementTcf'],
      getConsentMetadata: () => ({ gdpr: undefined }),
    });
    await install({ mode: 'identity', sharedIdHashRoute: '/_ts/api/v1/ec' });
    for (const [name, callback] of vi.mocked(prebid.onEvent).mock.calls as unknown as [
      string,
      () => void,
    ][]) {
      if (name === 'auctionInit') callback();
    }
    expect(window.fetch).not.toHaveBeenCalled();
  });

  it('reports a missing TCF handler only for a known bundle without the module', async () => {
    Object.assign(prebid, { installedModules: ['userId', 'sharedIdSystem'] });
    await install({ mode: 'identity', sharedIdHashRoute: '/_ts/api/v1/ec' });
    expect(vi.mocked(window.fetch).mock.calls[0][1]?.headers).toEqual({
      'X-TS-Prebid-TCF': 'none',
    });
  });

  it.each(['identity', 'auction'])(
    'serializes scope changes for the same TC string in %s mode',
    async (mode) => {
      const cmp = tcfCmp();
      page.__tcfapi = cmp.api;
      await install({ mode, sharedIdHashRoute: '/_ts/api/v1/ec' });
      expect(window.fetch).not.toHaveBeenCalled();
      cmp.emit(granted);
      cmp.emit({ ...granted, gdprApplies: false });
      expect(window.fetch).toHaveBeenCalledTimes(1);
      expect(window.fetch).toHaveBeenNthCalledWith(
        1,
        window.location.origin + '/_ts/api/v1/ec',
        expect.objectContaining({
          method: 'GET',
          credentials: 'same-origin',
          headers: { 'X-TS-Prebid-TCF': '1:CPa.AA' },
        })
      );
      calls[0].resolve(
        new Response(null, { status: 204, headers: { 'X-TS-Prebid-Hash': 'confirmed' } })
      );
      await settle();
      expect(window.fetch).toHaveBeenNthCalledWith(
        2,
        window.location.origin + '/_ts/api/v1/ec',
        expect.objectContaining({ method: 'GET', headers: { 'X-TS-Prebid-TCF': '0:CPa.AA' } })
      );
      calls[1].resolve(
        new Response(null, { status: 204, headers: { 'X-TS-Prebid-Hash': 'confirmed' } })
      );
      await settle();
      cmp.emit({ ...granted, gdprApplies: false });
      expect(window.fetch).toHaveBeenCalledTimes(2);
    }
  );
});

describe('EC route consent reporting through the Prebid integration', () => {
  it.each(['identity', 'auction'])(
    'makes no route call without an injected route in %s mode',
    async (mode) => {
      const cmp = tcfCmp();
      page.__tcfapi = cmp.api;
      await install({ mode });
      cmp.emit(granted);
      vi.advanceTimersByTime(3000);
      expect(cmp.api, 'should not even subscribe').not.toHaveBeenCalled();
      expect(window.fetch).not.toHaveBeenCalled();
    }
  );

  it('ignores a cross-origin route', async () => {
    const cmp = tcfCmp();
    page.__tcfapi = cmp.api;
    await install({ mode: 'identity', ecRoute: '//evil.example/ec' });
    cmp.emit(granted);
    expect(window.fetch).not.toHaveBeenCalled();
  });

  it('uses the checked same-origin destination when the document has an external base', async () => {
    const cmp = tcfCmp();
    page.__tcfapi = cmp.api;
    const base = document.createElement('base');
    base.href = 'https://assets.example/';
    document.head.append(base);
    try {
      await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
      cmp.emit(granted);
      const destination = vi.mocked(window.fetch).mock.calls[0][0] as string;
      expect(destination).toBe(`${window.location.origin}/_ts/api/v1/ec`);
      expect(new URL(destination, document.baseURI).origin).toBe(window.location.origin);
    } finally {
      base.remove();
    }
  });

  it('reports consent and merges the answer into a publisher auction', async () => {
    const cmp = tcfCmp();
    page.__tcfapi = cmp.api;
    await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
    cmp.emit(granted);
    expect(calls.map((call) => JSON.parse(call.body))).toEqual([{ tcString: 'CPa.AA' }]);

    calls[0].resolve(Response.json({ v: 1, eids: [routeId] }));
    await settle();
    (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } }).pbjs.requestBids({});
    expect(lastAuctionEids()).toEqual([routeId]);
  });

  it('merges writeback-only SharedID locally, deduplicates it and respects opt-out', async () => {
    const cmp = tcfCmp();
    page.__tcfapi = cmp.api;
    await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
    cmp.emit(granted);
    calls[0].resolve(Response.json({ v: 1, eids: [], sharedId: 'shared-id' }));
    await settle();
    const wrapped = (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } }).pbjs;
    wrapped.requestBids({});
    expect(lastAuctionEids()).toEqual([sharedId]);
    wrapped.requestBids({ ortb2: { user: { ext: { eids: [sharedId] } } } });
    expect(lastAuctionEids()).toEqual([sharedId]);
    expect(prebid.setConfig).not.toHaveBeenCalledWith(
      expect.objectContaining({ ortb2: expect.anything() })
    );
    expect(cookieValue('ts-eids')).toBeUndefined();
    cmp.emit({ ...granted, tcString: 'CPnext.AA' });
    calls[1].resolve(Response.json({ v: 1, eids: [sharedId], sharedId: 'shared-id' }));
    await settle();
    wrapped.requestBids({});
    expect(lastAuctionEids(), 'mirror plus separate SharedID is merged once').toEqual([sharedId]);
    document.cookie = '_pubcid_optout=; Path=/; Secure';
    wrapped.requestBids({});
    expect(lastAuctionEids()).toBeUndefined();
  });

  it.each(['pubcid.org', 'PUBCID.ORG', 'sharedid.org', 'SharedId.Org'])(
    'filters TS %s on empty-cookie opt-out while preserving publisher EIDs',
    async (source) => {
      setMirror([{ ...sharedId, source }, routeId]);
      document.cookie = '_pubcid_optout=; Path=/; Secure';
      await install({ mode: 'identity' });
      const wrapped = (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } })
        .pbjs;
      wrapped.requestBids({ ortb2: { user: { ext: { eids: [sharedId] } } } });
      expect(lastAuctionEids()).toEqual([sharedId, routeId]);
    }
  );

  it('reports replacement-CMP withdrawal after an obsolete callback reuses its listener ID', async () => {
    function independentCmp() {
      const listeners = new Map<number, TcfCallback>();
      return {
        listeners,
        api: vi.fn((command: string, _version: number, callback: TcfCallback, id?: number) => {
          if (command === 'addEventListener') listeners.set(1, callback);
          if (command === 'removeEventListener') listeners.delete(id!);
        }),
        emit(data: Record<string, unknown>) {
          for (const callback of listeners.values()) callback({ ...data, listenerId: 1 }, true);
        },
      };
    }
    const first = independentCmp();
    page.__tcfapi = first.api;
    await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
    first.emit(granted);
    calls[0].resolve(Response.json({ v: 1, eids: [routeId] }));
    await settle();
    const stale = first.listeners.get(1)!;
    const second = independentCmp();
    page.__tcfapi = second.api;
    await vi.advanceTimersByTimeAsync(1000);
    second.emit(granted);
    stale({ ...granted, listenerId: 1 }, true);
    second.emit({ ...granted, tcString: 'CPwithdraw.AA', purpose: { consents: { 1: false } } });

    expect(calls.map((call) => JSON.parse(call.body).tcString)).toEqual([
      'CPa.AA',
      'CPwithdraw.AA',
    ]);
    (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } }).pbjs.requestBids({});
    expect(
      lastAuctionEids(),
      'replacement withdrawal suppresses the previously applied route ID'
    ).toBeUndefined();
  });

  it.each([
    { kind: 'tcf', failure: 'refuse' },
    { kind: 'tcf', failure: 'throw' },
    { kind: 'gpp', failure: 'refuse' },
    { kind: 'gpp', failure: 'throw' },
  ])(
    'bounds discovery after $kind $failure and preserves lifecycle recovery',
    async ({ kind, failure }) => {
      let ready = false;
      const listeners = new Set<TcfCallback>();
      const warnings = vi.spyOn(console, 'warn').mockImplementation(() => {});
      const api = vi.fn((command: string, versionOrCallback: unknown, callback?: TcfCallback) => {
        if (command === 'removeEventListener') return;
        const cb = kind === 'tcf' ? callback! : (versionOrCallback as TcfCallback);
        if (!ready) {
          if (failure === 'throw') throw new Error('synthetic CMP unavailable');
          cb(kind === 'tcf' ? { listenerId: 1 } : undefined, false);
          return;
        }
        if (command === 'addEventListener') {
          listeners.add(cb);
          if (kind === 'gpp')
            cb({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
        } else if (command === 'ping') {
          cb(
            {
              gppVersion: '1.1',
              signalStatus: 'ready',
              gppString: contract.cases[6].body.gppString,
              applicableSections: contract.cases[6].body.applicableSections,
            },
            true
          );
        }
      });
      page[kind === 'tcf' ? '__tcfapi' : '__gpp'] = api;
      await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
      const attempts = api.mock.calls.length;
      expect(attempts, 'should attempt capture at installation').toBeGreaterThan(0);
      const warningCount = warnings.mock.calls.length;
      await vi.advanceTimersByTimeAsync(10_000);
      expect(api, 'capture ticks must only discover a different API').toHaveBeenCalledTimes(
        attempts
      );
      expect(warnings).toHaveBeenCalledTimes(warningCount);
      ready = true;
      document.dispatchEvent(new Event('visibilitychange'));
      if (kind === 'tcf') for (const cb of listeners) cb({ ...granted, listenerId: 1 }, true);
      expect(calls, 'same-function recovery must reach the actual route POST').toHaveLength(1);
      calls[0].resolve(Response.json({ v: 1, eids: [routeId] }));
      await settle();
      expect(listeners.size, 'recovery must install exactly one listener').toBe(1);
    }
  );

  it.each(
    ['tcf', 'gpp'].flatMap((kind) =>
      ['load', 'DOMContentLoaded', 'visibilitychange', 'pageshow'].map((event) => ({ kind, event }))
    )
  )('recovers an unchanged $kind API after startup failure on $event', async ({ kind, event }) => {
    let ready = false;
    let gppString = contract.cases[6].body.gppString!;
    let applicableSections = contract.cases[6].body.applicableSections!;
    const listeners = new Set<TcfCallback>();
    const api = vi.fn((command: string, versionOrCallback: unknown, callback?: TcfCallback) => {
      if (!ready) throw new Error('CMP not initialized');
      if (kind === 'tcf') {
        if (command === 'addEventListener') listeners.add(callback!);
      } else {
        const cb = versionOrCallback as (data: unknown, success: boolean) => void;
        if (command === 'ping')
          cb(
            {
              gppVersion: '1.1',
              signalStatus: 'ready',
              gppString,
              applicableSections,
            },
            true
          );
        if (command === 'addEventListener') {
          listeners.add(cb);
          cb({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
        }
      }
    });
    page[kind === 'tcf' ? '__tcfapi' : '__gpp'] = api;
    await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
    expect(calls).toHaveLength(0);
    const attempts = api.mock.calls.length;
    ready = true;
    window.dispatchEvent(new Event('focus'));
    expect(api, 'focus pumps queued reports without retrying CMP capture').toHaveBeenCalledTimes(
      attempts
    );
    const recover = (): void => {
      if (event === 'pageshow')
        window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
      else document.dispatchEvent(new Event(event));
    };
    recover();
    if (kind === 'tcf') for (const cb of listeners) cb({ ...granted, listenerId: 1 }, true);
    expect(calls).toHaveLength(1);
    recover();
    expect(listeners.size).toBe(1);
    calls[0].resolve(Response.json({ v: 1, eids: [routeId] }));
    await settle();
    if (kind === 'tcf')
      for (const cb of listeners)
        cb(
          { ...granted, tcString: 'CPwithdraw.AA', purpose: { consents: {} }, listenerId: 1 },
          true
        );
    else {
      gppString = contract.cases[7].body.gppString!;
      applicableSections = contract.cases[7].body.applicableSections!;
      for (const cb of listeners) cb({ eventName: 'sectionChange' }, true);
    }
    expect(calls).toHaveLength(2);
    expect(JSON.parse(calls[1].body)).toEqual(
      kind === 'tcf' ? { tcString: 'CPwithdraw.AA' } : { gppString, applicableSections }
    );
    const wrapped = (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } }).pbjs;
    wrapped.requestBids({});
    expect(lastAuctionEids()).toBeUndefined();
  });

  it('discovers a CMP that appears after install on the capture tick', async () => {
    await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
    const cmp = tcfCmp();
    page.__tcfapi = cmp.api;
    vi.advanceTimersByTime(1000);
    cmp.emit(granted);
    expect(calls).toHaveLength(1);
  });

  it('keeps IDs out of Prebid after a withdrawal issued while a grant is in flight', async () => {
    const cmp = tcfCmp();
    page.__tcfapi = cmp.api;
    await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
    cmp.emit(granted);
    cmp.emit({ ...granted, tcString: 'CPb.AA', purpose: { consents: { 1: false } } });

    // The grant's late answer re-sets the mirror before the withdrawal is answered.
    setMirror([routeId]);
    calls[0].resolve(Response.json({ v: 1, eids: [routeId] }));
    await settle();
    const wrapped = (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } }).pbjs;
    wrapped.requestBids({});
    expect(lastAuctionEids(), 'no ID while the withdrawal is pending').toBeUndefined();

    expect(calls.map((call) => JSON.parse(call.body).tcString)).toEqual(['CPa.AA', 'CPb.AA']);
    document.cookie = `${mirrorName}=; Path=/; Secure; Max-Age=0`;
    calls[1].resolve(Response.json({ v: 1, eids: [] }));
    await settle();
    wrapped.requestBids({});
    expect(lastAuctionEids(), 'no ID after the withdrawal is answered').toBeUndefined();
  });

  it('reports consent in auction mode without merging IDs client-side', async () => {
    const cmp = tcfCmp();
    page.__tcfapi = cmp.api;
    setMirror([routeId]);
    await install({ mode: 'auction', ecRoute: '/_ts/api/v1/ec' });
    cmp.emit(granted);
    expect(calls).toHaveLength(1);
    calls[0].resolve(Response.json({ v: 1, eids: [routeId] }));
    await settle();
    (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } }).pbjs.requestBids({
      adUnits: [],
    });
    expect(lastAuctionEids()).toBeUndefined();
  });
});

describe('SharedID opt-out through the Prebid integration', () => {
  it('copies a localStorage opt-out at install in auction mode', async () => {
    localStorage.setItem('_pubcid_optout', '1');
    await install({ mode: 'auction' });
    expect(cookieValue('_pubcid_optout')).toBe('1');
  });

  it('copies a later opt-out before the next auction-mode request', async () => {
    await install({ mode: 'auction' });
    expect(cookieValue('_pubcid_optout')).toBeUndefined();
    localStorage.setItem('_pubcid_optout', '1');
    (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } }).pbjs.requestBids({
      adUnits: [],
    });
    expect(cookieValue('_pubcid_optout')).toBe('1');
  });

  it('drops mirrored SharedID from identity-mode auctions while opted out', async () => {
    setMirror([sharedId, routeId]);
    await install({ mode: 'identity' });
    const wrapped = (window as unknown as { pbjs: { requestBids: (o: unknown) => unknown } }).pbjs;
    wrapped.requestBids({});
    expect(lastAuctionEids()).toEqual([sharedId, routeId]);
    localStorage.setItem('_pubcid_optout', '1');
    wrapped.requestBids({});
    expect(lastAuctionEids()).toEqual([routeId]);
  });
});

describe('GPP US refusal through the Prebid integration', () => {
  const nativeId = { source: 'sharedid.org', uids: [{ id: 'synthetic-native-id', atype: 1 }] };
  const usnat = (refused: boolean) => [
    {
      Version: 2,
      SaleOptOut: refused ? 1 : 2,
      SharingOptOut: refused ? 1 : 2,
      TargetedAdvertisingOptOut: refused ? 1 : 2,
      KnownChildSensitiveDataConsents: [0, 0, 0],
    },
    { SubsectionType: 1, Gpc: false },
  ];
  const reading = (gppString: string, refused: boolean) => ({
    ...ready(gppString),
    parsedSections: { usnat: usnat(refused) },
  });

  it('shares one late CMP reading between the EC route report and the auction', async () => {
    prebid.getUserIdsAsEids.mockReturnValue([nativeId] as never);
    await install({ mode: 'auction', ecRoute: '/_ts/api/v1/ec' });
    const spec = prebid.registerBidAdapter.mock.calls[0][2] as {
      buildRequests: (bids: unknown[]) => { data: string };
    };
    const build = () => JSON.parse(spec.buildRequests([{ adUnitCode: 'slot', bidder: 'x' }]).data);
    expect(build().eids).toEqual([nativeId]);

    page.__gpp = gppCmp(reading('synthetic-late-refusal', true)).api;

    expect(calls.map((call) => JSON.parse(call.body).gppString)).toEqual([
      'synthetic-late-refusal',
    ]);
    expect(build()).not.toHaveProperty('eids');
  });

  it.each([
    [false, true],
    [true, false],
  ])('writes identity-mode ts-eids only without a refusal (refused: %s)', async (refused, kept) => {
    prebid.getUserIdsAsEids.mockReturnValue([nativeId] as never);
    document.cookie = 'ts-eids=synthetic-stale; Path=/; Secure';
    page.__gpp = gppCmp(reading('synthetic-gpp', refused)).api;
    await install({ mode: 'identity' });
    vi.advanceTimersByTime(1000);

    const value = cookieValue('ts-eids');
    if (kept) expect(JSON.parse(atob(value!))).toEqual([nativeId]);
    else expect(value).toBeUndefined();
  });

  it('reports every synchronous startup reading to the EC route in order', async () => {
    let state = reading('synthetic-gpp-first', false);
    page.__gpp = ((command: string, callback: (data: unknown, success?: boolean) => void) => {
      if (command === 'ping') callback(state, true);
      else if (command === 'addEventListener') {
        callback({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
        state = reading('synthetic-gpp-second', true);
        callback({ eventName: 'sectionChange', listenerId: 1 }, true);
      }
    }) as unknown;
    await install({ mode: 'auction', ecRoute: '/_ts/api/v1/ec' });

    const posted: string[] = [];
    for (let i = 0; i < 5 && calls.length > 0; i++) {
      for (const call of calls.splice(0)) {
        posted.push(JSON.parse(call.body).gppString);
        call.resolve(Response.json({ v: 1, eids: [] }));
      }
      await settle();
    }
    expect(posted).toEqual(['synthetic-gpp-first', 'synthetic-gpp-second']);
  });

  it('keeps TCF-first reporting when both CMPs are replaced behind another capture', async () => {
    // A TCF API that answers its subscription at once, as a loaded CMP does.
    const tcfAnswering = (data: Record<string, unknown>) =>
      vi.fn((command: string, _version: number, callback: TcfCallback) => {
        if (command === 'addEventListener') callback({ ...data, listenerId: 1 }, true);
      });
    const withdrawn = {
      ...granted,
      tcString: 'CPw.AA',
      purpose: { consents: { 1: false, 4: false } },
    };
    page.__tcfapi = tcfAnswering(granted);
    page.__gpp = gppCmp(reading('synthetic-gpp-first', false)).api;
    const foreign = new GppConsentCapture(window as GppWindow, vi.fn(), vi.fn());
    foreign.start();
    try {
      await install({ mode: 'identity', ecRoute: '/_ts/api/v1/ec' });
      for (let i = 0; i < 5 && calls.length > 0; i++) {
        for (const call of calls.splice(0)) call.resolve(Response.json({ v: 1, eids: [] }));
        await settle();
      }

      page.__tcfapi = tcfAnswering(withdrawn);
      page.__gpp = gppCmp(reading('synthetic-gpp-second', false)).api;
      vi.advanceTimersByTime(1000);

      const posted = calls.map((call) => JSON.parse(call.body));
      expect(posted.length).toBeGreaterThan(0);
      expect(posted[0].tcString).toBe('CPw.AA');
      expect(
        posted.some(
          (body) => body.gppString === 'synthetic-gpp-second' && body.tcString === 'CPa.AA'
        )
      ).toBe(false);
    } finally {
      foreign.stop();
    }
  });
});
