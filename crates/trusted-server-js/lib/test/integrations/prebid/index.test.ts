import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

function apsRenderer() {
  const bid = envelope.seatbid[0].bid[0];
  return {
    type: 'aps' as const,
    version: 1 as const,
    accountId: 'example-account-id',
    bidId: bid.id,
    creativeId: 'fictional-creative-id',
    tagType: 'iframe' as const,
    creativeUrl: bid.ext.creativeurl,
    aaxResponse: btoa(JSON.stringify(envelope)),
    width: bid.w,
    height: bid.h,
  };
}

// Exact stems recorded by a publisher build with these modules loaded.
const INSTALLED_MODULES = [
  'userId',
  'sharedIdSystem',
  'identityLinkIdSystem',
  'consentManagementTcf',
  'tcfControl',
];

const MANAGED_USER_ID = {
  name: 'identityLink',
  params: { pid: '999', notUse3P: false },
  storage: {
    type: 'cookie' as const,
    name: 'idl_env',
    expires: 15,
    refreshInSeconds: 1800,
  },
};

/**
 * TCF API mock that answers an `addEventListener` subscription immediately with
 * a settled consent decision.
 *
 * Managed seeding waits for a terminal CMP result, so a stub that never answers
 * leaves every managed entry deferred by design.
 */
function terminalCmp(tcData: Record<string, unknown> = {}) {
  let nextListenerId = 1;
  return vi.fn(
    (
      command: string,
      _version?: number,
      callback?: (result: unknown, success: boolean) => void,
      parameter?: unknown
    ) => {
      if (typeof callback !== 'function') return;
      if (command === 'addEventListener') {
        callback(
          {
            gdprApplies: true,
            eventStatus: 'tcloaded',
            tcString: 'CPexampleTCStringForTests',
            listenerId: nextListenerId++,
            ...tcData,
          },
          true
        );
      } else if (command === 'removeEventListener') {
        callback(parameter !== undefined, true);
      }
    }
  );
}

/**
 * TCF API mock that registers subscriptions without answering them.
 *
 * Real CMPs answer asynchronously, which is the only way to reach the states
 * where a subscription is retired, or refused, before its first callback.
 */
function pendingCmp() {
  let nextListenerId = 1;
  const listeners = new Map<number, (result: unknown, success: boolean) => void>();
  const removed: unknown[] = [];
  const api = vi.fn(
    (
      command: string,
      _version?: number,
      callback?: (result: unknown, success: boolean) => void,
      parameter?: unknown
    ) => {
      if (command === 'addEventListener' && typeof callback === 'function') {
        listeners.set(nextListenerId++, callback);
      } else if (command === 'removeEventListener') {
        removed.push(parameter);
        listeners.delete(parameter as number);
        callback?.(true, true);
      }
    }
  );
  return {
    api,
    removed,
    listenerCount: () => listeners.size,
    /** Answers every outstanding subscription with `tcData`. */
    answer(tcData: Record<string, unknown> = {}) {
      for (const [listenerId, callback] of listeners) {
        callback(
          {
            gdprApplies: true,
            eventStatus: 'tcloaded',
            tcString: 'CPexampleTCStringForTests',
            listenerId,
            ...tcData,
          },
          true
        );
      }
    },
    /** Refuses every outstanding subscription the way a CMP reports failure. */
    refuse() {
      for (const callback of listeners.values()) {
        callback(null, false);
      }
    },
  };
}

const EXPECTED_MANAGED_USER_ID = {
  name: 'identityLink',
  params: { pid: '999', notUse3P: false },
  storage: {
    type: 'cookie',
    name: 'idl_env',
    expires: 15,
    refreshInSeconds: 1800,
  },
};

/** Loose bid shape used by the requestBids shim tests. */
interface TestBid {
  bidder: string;
  params?: Record<string, unknown>;
}

/** Loose ad unit shape used by the requestBids shim tests. */
interface TestAdUnit {
  code?: string;
  bids?: TestBid[];
}

/** Window properties the prebid shim reads and writes in these tests. */
interface InjectedPrebidTestConfig {
  mode?: 'auction' | 'identity';
  accountId?: string;
  timeout?: number;
  debug?: boolean;
  auctionEnabled?: boolean;
  serverSideBidders?: string[];
  clientSideBidders?: string[];
  excludedGamAdUnitPathSuffixes?: unknown;
  managedUserIds?: Array<typeof MANAGED_USER_ID>;
}

interface TestGoogletag {
  cmd: { push: (fn: () => void) => void };
  pubads: () => unknown;
}

interface ApsPrebidTestEntry {
  adUnitCode: string;
  markUsed(): void;
}

interface PrebidTestWindow {
  pbjs?: unknown;
  __tcfapi?: unknown;
  tsjs?: {
    apsPrebidRenderers?: Record<string, ApsPrebidTestEntry>;
    [key: string]: unknown;
  };
  googletag?: TestGoogletag;
  __tsjs_prebid?: InjectedPrebidTestConfig;
  __tsjsPrebidShimInstalled?: boolean;
  __tsjs_prebid_diagnostics?: {
    userIdModules?: {
      includedModules: string[];
      configuredUserIdNames: string[];
      missingConfiguredUserIdNames: string[];
    };
  };
}

const testWindow = window as unknown as PrebidTestWindow;

// Every bundle shares one context provider map on this global symbol.
const CONTEXT_PROVIDERS_KEY = Symbol.for('trusted-server.contextProviders');

/** Removes every registered context provider so tests start with none. */
function clearContextProviders(): void {
  delete (globalThis as typeof globalThis & { [CONTEXT_PROVIDERS_KEY]?: unknown })[
    CONTEXT_PROVIDERS_KEY
  ];
}

/** Argument type accepted by the shimmed `pbjs.requestBids`. */
type RequestBidsArg = Parameters<ReturnType<typeof installPrebidNpm>['requestBids']>[0];

/** The bid adapter spec object registered via `pbjs.registerBidAdapter`. */
interface TestAdapterSpec {
  onTimeout?: (bids: Array<Record<string, unknown>>) => void;
  onBidderError?: (value: {
    error: unknown;
    bidderRequest: { bids: Array<Record<string, unknown>> };
  }) => void;
  code: string;
  supportedMediaTypes: string[];
  isBidRequestValid: (bid: Record<string, unknown>) => boolean;
  buildRequests: (
    bidRequests: Array<Record<string, unknown>>,
    bidderRequest?: Record<string, unknown>
  ) => {
    method: string;
    url: string;
    data: Record<string, unknown>;
    options: Record<string, unknown>;
  };
  interpretResponse: (
    response: Record<string, unknown>,
    request?: Record<string, unknown>
  ) => Array<Record<string, unknown>>;
}

// Define mocks using vi.hoisted so they exist before the module under test is
// imported. The shim reads Prebid.js from the `window.pbjs` global (owned by
// the external bundle in production), so tests install the mock there instead
// of mocking module imports.
const {
  mockSetConfig,
  mockMergeConfig,
  mockProcessQueue,
  mockRequestBids,
  mockRegisterBidAdapter,
  mockGetUserIdsAsEids,
  mockGetConfig,
  mockRemoveAdUnit,
  mockMarkWinningBidAsUsed,
  mockOnEvent,
  mockPbjs,
} = vi.hoisted(() => {
  const mockSetConfig = vi.fn();
  // Prebid's public mergeConfig closes over its internal setConfig rather than
  // calling pbjs.setConfig, so wrapping setConfig alone cannot intercept it.
  const mockMergeConfig = vi.fn((config: unknown) => mockSetConfig(config));
  const mockProcessQueue = vi.fn();
  const mockRequestBids = vi.fn();
  const mockRegisterBidAdapter = vi.fn();
  const mockMarkWinningBidAsUsed = vi.fn();
  const mockOnEvent = vi.fn();
  const mockGetUserIdsAsEids = vi.fn(
    () => [] as Array<{ source: string; uids?: Array<{ id: string; atype?: number }> }>
  );
  const mockGetConfig = vi.fn();

  const mockRemoveAdUnit = vi.fn((adUnitCode?: string | string[]) => {
    if (!adUnitCode) {
      mockPbjs.adUnits = [];
      return;
    }
    const codes = new Set(Array.isArray(adUnitCode) ? adUnitCode : [adUnitCode]);
    mockPbjs.adUnits = mockPbjs.adUnits.filter((unit) => !codes.has(unit.code));
  });
  const mockPbjs: {
    setConfig: typeof mockSetConfig;
    mergeConfig: typeof mockMergeConfig;
    processQueue: typeof mockProcessQueue;
    requestBids: typeof mockRequestBids;
    registerBidAdapter: typeof mockRegisterBidAdapter;
    getUserIdsAsEids: typeof mockGetUserIdsAsEids;
    getConfig: typeof mockGetConfig;
    installedModules?: unknown;
    que: Array<() => void>;
    removeAdUnit: ReturnType<typeof vi.fn>;
    markWinningBidAsUsed: typeof mockMarkWinningBidAsUsed;
    adUnits: TestAdUnit[];
    setTargetingForGPTAsync?: (adUnitCodes?: string[]) => void;
    [key: string]: unknown;
  } = {
    setConfig: mockSetConfig,
    mergeConfig: mockMergeConfig,
    processQueue: mockProcessQueue,
    requestBids: mockRequestBids,
    registerBidAdapter: mockRegisterBidAdapter,
    getUserIdsAsEids: mockGetUserIdsAsEids,
    getConfig: mockGetConfig,
    removeAdUnit: mockRemoveAdUnit,
    markWinningBidAsUsed: mockMarkWinningBidAsUsed,
    onEvent: mockOnEvent,
    adUnits: [] as TestAdUnit[],
    setTargetingForGPTAsync: undefined as ((adUnitCodes?: string[]) => void) | undefined,
    que: [] as Array<() => void>,
    cmd: [] as Array<() => void>,
  };

  // The installer reads the live publisher global when its IIFE runs.
  (globalThis.window as unknown as { pbjs?: unknown }).pbjs = mockPbjs;

  return {
    mockSetConfig,
    mockMergeConfig,
    mockProcessQueue,
    mockRequestBids,
    mockRegisterBidAdapter,
    mockGetUserIdsAsEids,
    mockGetConfig,
    mockRemoveAdUnit,
    mockMarkWinningBidAsUsed,
    mockOnEvent,
    mockPbjs,
  };
});

import {
  collectBidders,
  getInjectedConfig,
  auctionBidsToPrebidBids,
  installPrebidNpm,
  installRefreshHandler,
} from '../../../src/integrations/prebid/index';
import { installTsAdInit } from '../../../src/integrations/gpt/index';
import { registerContextProvider } from '../../../src/core/context';
import type { AuctionBid } from '../../../src/core/auction';
import {
  claimFirstImpressionForTrustedServer,
  consumePublisherFirstImpressionDelivery,
  firstImpressionClaim,
  observeFirstImpressionGptLifecycle,
  registerPublisherFirstImpressionAuctions,
  releasePublisherFirstImpressionAuction,
  releaseTrustedServerFirstImpressionClaim,
  reservePublisherFirstImpressionFallback,
} from '../../../src/core/first_impression';
import { log } from '../../../src/core/log';
import type { GppApi, GppWindow } from '../../../src/shared/gpp_capture';
import { cmp, ready, usnat } from '../../helpers/gpp_cmp';
import type { TsjsApi } from '../../../src/core/types';
import { GptDiagnosticsObserver } from '../../../src/integrations/gpt_diagnostics/observer';
import { GptDiagnosticsStore } from '../../../src/integrations/gpt_diagnostics/store';
import envelope from '../../fixtures/aps-renderer-v1.json';
import { installTraceRuntime } from '../../../src/trace/runtime';
import { gptTransport } from '../../trace/gpt-fixtures';
import { SLOT_TOKEN } from '../../trace/fixtures';

// Each test gets a new page's installation state.
beforeEach(() => {
  delete testWindow.__tsjsPrebidShimInstalled;
  mockPbjs.setConfig = mockSetConfig;
  mockPbjs.mergeConfig = mockMergeConfig;
  mockPbjs.installedModules = [...INSTALLED_MODULES];
  delete mockPbjs['__tsManagedUserIdsSetConfigInstalled'];
});

function runPublisherQueue() {
  for (const callback of mockPbjs.que.splice(0)) callback();
}

describe('prebid/collectBidders', () => {
  it('returns empty array for empty ad units', () => {
    expect(collectBidders([])).toEqual([]);
  });

  it('returns empty array for ad units without bids', () => {
    expect(collectBidders([{}, { bids: [] }])).toEqual([]);
  });

  it('collects unique bidders from ad units', () => {
    const adUnits = [
      { bids: [{ bidder: 'appnexus' }, { bidder: 'rubicon' }] },
      { bids: [{ bidder: 'appnexus' }, { bidder: 'openx' }] },
    ];
    const result = collectBidders(adUnits);
    expect(result).toHaveLength(3);
    expect(result).toContain('appnexus');
    expect(result).toContain('rubicon');
    expect(result).toContain('openx');
  });

  it('skips bids without a bidder field', () => {
    const adUnits = [{ bids: [{ bidder: 'kargo' }, {}] }];
    expect(collectBidders(adUnits)).toEqual(['kargo']);
  });
});

describe('prebid/getInjectedConfig', () => {
  afterEach(() => {
    delete testWindow.__tsjs_prebid;
  });

  it('returns undefined when window.__tsjs_prebid is not set', () => {
    expect(getInjectedConfig()).toBeUndefined();
  });

  it('returns the injected config when present', () => {
    testWindow.__tsjs_prebid = { accountId: 'server-42', timeout: 2000 };
    expect(getInjectedConfig()).toEqual({ accountId: 'server-42', timeout: 2000 });
  });
});

describe('prebid/auctionBidsToPrebidBids', () => {
  it('maps AuctionBid[] to Prebid bid response objects', () => {
    const auctionBids: AuctionBid[] = [
      {
        impid: 'div-gpt-1',
        adm: '<div>Ad</div>',
        price: 3.5,
        width: 300,
        height: 250,
        seat: 'appnexus',
        creativeId: 'cr-123',
        adomain: ['example.com'],
      },
    ];
    const bidRequests = [{ adUnitCode: 'div-gpt-1', bidId: 'bid-abc' }];

    const result = auctionBidsToPrebidBids(auctionBids, bidRequests, true);

    expect(result).toHaveLength(1);
    expect(result[0]).toEqual({
      requestId: 'bid-abc',
      cpm: 3.5,
      width: 300,
      height: 250,
      ad: '<div>Ad</div>',
      ttl: 300,
      creativeId: 'cr-123',
      netRevenue: true,
      currency: 'USD',
      bidderCode: 'appnexus',
      meta: { advertiserDomains: ['example.com'] },
    });
  });

  it('preserves an APS renderer without converting it to executable markup', () => {
    const renderer = apsRenderer();
    const auctionBids: AuctionBid[] = [
      {
        impid: 'div-aps',
        adm: '<script>must not become Prebid ad markup</script>',
        renderer,
        price: 1.23,
        width: 300,
        height: 250,
        seat: 'aps',
        creativeId: 'fictional-creative-id',
        adomain: ['advertiser.example'],
      },
    ];

    const result = auctionBidsToPrebidBids(
      auctionBids,
      [{ adUnitCode: 'div-aps', bidId: 'prebid-request-id' }],
      true
    );

    expect(result).toHaveLength(1);
    expect(result[0]).toEqual(
      expect.objectContaining({
        requestId: 'prebid-request-id',
        bidderCode: 'aps',
        ad: '',
        trustedServerRenderer: renderer,
        meta: expect.objectContaining({ trustedServerRenderer: renderer }),
      })
    );
  });

  it('drops an APS bid whose renderer fails admission validation', () => {
    const result = auctionBidsToPrebidBids(
      [
        {
          impid: 'div-aps',
          adm: '',
          renderer: { ...apsRenderer(), aaxResponse: 'invalid' },
          price: 1.23,
          width: 300,
          height: 250,
          seat: 'aps',
          creativeId: 'fictional-creative-id',
          adomain: [],
        },
      ],
      [{ adUnitCode: 'div-aps', bidId: 'prebid-request-id' }],
      true
    );

    expect(result).toEqual([]);
  });

  it('falls back to impid when no matching bidRequest found', () => {
    const auctionBids: AuctionBid[] = [
      {
        impid: 'div-gpt-2',
        adm: '<div>Ad2</div>',
        price: 2.0,
        width: 728,
        height: 90,
        seat: 'rubicon',
        creativeId: 'cr-456',
        adomain: [],
      },
    ];

    const result = auctionBidsToPrebidBids(auctionBids, [], true);

    expect(result).toHaveLength(1);
    expect(result[0].requestId).toBe('div-gpt-2');
    expect(result[0].cpm).toBe(2.0);
  });

  it('handles multiple bids across different impids', () => {
    const auctionBids: AuctionBid[] = [
      {
        impid: 'slot-a',
        adm: '<div>A</div>',
        price: 1.0,
        width: 300,
        height: 250,
        seat: 'bidderA',
        creativeId: 'cr-a',
        adomain: [],
      },
      {
        impid: 'slot-b',
        adm: '<div>B</div>',
        price: 2.0,
        width: 728,
        height: 90,
        seat: 'bidderB',
        creativeId: 'cr-b',
        adomain: ['b.com'],
      },
    ];
    const bidRequests = [
      { adUnitCode: 'slot-a', bidId: 'req-a' },
      { adUnitCode: 'slot-b', bidId: 'req-b' },
    ];

    const result = auctionBidsToPrebidBids(auctionBids, bidRequests, true);

    expect(result).toHaveLength(2);
    expect(result[0].requestId).toBe('req-a');
    expect(result[1].requestId).toBe('req-b');
  });
});

describe('prebid/installPrebidNpm', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockSetConfig.mockReset();
    mockProcessQueue.mockReset();
    // Reset requestBids to the mock so each test starts fresh
    mockPbjs.requestBids = mockRequestBids;
    mockPbjs.setConfig = mockSetConfig;
    mockPbjs.mergeConfig = mockMergeConfig;
    mockPbjs.processQueue = mockProcessQueue;
    mockPbjs.adUnits = [];
    mockPbjs.que = [];
    mockPbjs.getConfig = mockGetConfig;
    mockGetUserIdsAsEids.mockReset();
    mockGetUserIdsAsEids.mockReturnValue([]);
    mockGetConfig.mockReset();
    document.cookie = 'ts-eids=; Path=/; Max-Age=0';
    delete testWindow.__tsjs_prebid;
    delete testWindow.__tsjs_prebid_diagnostics;
    delete testWindow.__tcfapi;
    delete testWindow.tsjs;
    delete mockPbjs['__tsApsBidResponseListenerInstalled'];
    delete mockPbjs['__tsManagedUserIdsSetConfigInstalled'];
    delete mockPbjs.bidderSettings;
  });

  // Publishers and identity SDKs can set EIDs through
  // `pbjs.setConfig({ ortb2: { user: { ext: { eids } } } })` instead of the
  // User ID Module. Prebid exposes that global first-party data via
  // `getConfig('ortb2')`.
  function configureOrtb2Eids(eids: unknown): void {
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'ortb2' ? { user: { ext: { eids } } } : undefined
    );
  }

  afterEach(() => {
    delete mockPbjs.bidderSettings;
    vi.restoreAllMocks();
  });

  it('registers the trustedServer bid adapter', () => {
    installPrebidNpm();

    expect(mockRegisterBidAdapter).toHaveBeenCalledTimes(1);
    expect(mockRegisterBidAdapter).toHaveBeenCalledWith(
      undefined,
      'trustedServer',
      expect.objectContaining({
        code: 'trustedServer',
        supportedMediaTypes: ['banner'],
        isBidRequestValid: expect.any(Function),
        buildRequests: expect.any(Function),
        interpretResponse: expect.any(Function),
      })
    );
  });

  it('registers normalized APS descriptors at bidAccepted under Prebid generated ad IDs', () => {
    installPrebidNpm();

    const bidAcceptedListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidAccepted'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    expect(bidAcceptedListener).toBeTypeOf('function');

    const renderer = apsRenderer();
    const normalizedBid: Record<string, unknown> = {
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'prebid-generated-ad-id',
      adUnitCode: 'div-aps',
      ttl: 300,
      meta: { trustedServerRenderer: renderer },
    };
    bidAcceptedListener!(normalizedBid);

    const entry = testWindow.tsjs?.apsPrebidRenderers?.['prebid-generated-ad-id'];
    expect(entry).toEqual(
      expect.objectContaining({
        adUnitCode: 'div-aps',
        renderer,
        expiresAt: expect.any(Number),
        markUsed: expect.any(Function),
      })
    );

    expect(normalizedBid).not.toHaveProperty('trustedServerRenderer');
    expect(normalizedBid['meta']).not.toHaveProperty('trustedServerRenderer');
    entry?.markUsed();
    expect(mockMarkWinningBidAsUsed).toHaveBeenCalledWith({
      adId: 'prebid-generated-ad-id',
      events: true,
    });
  });

  it('keeps bidResponse as a top-level renderer compatibility fallback', () => {
    installPrebidNpm();
    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    const renderer = apsRenderer();

    bidResponseListener!({
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'fallback-ad-id',
      adUnitCode: 'div-aps',
      trustedServerRenderer: renderer,
    });

    expect(testWindow.tsjs?.apsPrebidRenderers?.['fallback-ad-id']?.renderer).toEqual(renderer);
  });

  it('makes failed APS renderer registrations ineligible when zero-CPM bids are allowed', () => {
    const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => {});
    installPrebidNpm();

    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    const malformedBid: Record<string, unknown> = {
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'malformed-ad-id',
      adUnitCode: 'div-aps',
      ttl: 300,
      cpm: 1.23,
      meta: { trustedServerRenderer: { ...apsRenderer(), aaxResponse: 'invalid' } },
    };
    bidResponseListener!(malformedBid);
    bidResponseListener!({
      adapterCode: 'publisherAdapter',
      bidderCode: 'aps',
      adId: 'foreign-ad-id',
      adUnitCode: 'div-aps',
      trustedServerRenderer: apsRenderer(),
    });

    expect(testWindow.tsjs?.apsPrebidRenderers?.['malformed-ad-id']).toBeUndefined();
    expect(testWindow.tsjs?.apsPrebidRenderers?.['foreign-ad-id']).toBeUndefined();
    expect(malformedBid).not.toHaveProperty('trustedServerRenderer');
    expect(malformedBid['meta']).not.toHaveProperty('trustedServerRenderer');
    // Prebid's allowZeroCpmBids path still requires cpm >= 0.
    expect(malformedBid['cpm']).toBe(-1);
    expect(warnSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] rejected APS renderer capability that failed registration'
    );
  });

  it('falls back to the meta APS renderer when the top-level carrier is null', () => {
    installPrebidNpm();

    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    expect(bidResponseListener).toBeTypeOf('function');

    const renderer = apsRenderer();
    bidResponseListener!({
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'null-carrier-ad-id',
      adUnitCode: 'div-aps',
      trustedServerRenderer: null,
      meta: { trustedServerRenderer: renderer },
    });

    expect(testWindow.tsjs?.apsPrebidRenderers?.['null-carrier-ad-id']?.renderer).toEqual(renderer);
  });

  it('registers APS renderer via meta when Prebid strips the custom top-level field', () => {
    installPrebidNpm();

    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    expect(bidResponseListener).toBeTypeOf('function');

    const renderer = apsRenderer();
    const [built] = auctionBidsToPrebidBids(
      [
        {
          impid: 'div-aps',
          renderer,
          price: 1.0,
          width: 300,
          height: 250,
          seat: 'aps',
          creativeId: 'cr-aps',
          adomain: [],
        },
      ],
      [{ adUnitCode: 'div-aps', bidId: 'req-strip' }],
      true
    );

    // Prebid delivered the bid with the custom top-level field REMOVED — only
    // first-class fields (requestId, meta) survive normalization.
    const delivered: Record<string, unknown> = {
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'stripped-field-ad-id',
      adUnitCode: 'div-aps',
      ttl: 300,
      requestId: built.requestId,
      meta: built.meta,
    };
    bidResponseListener!(delivered);

    const entry = testWindow.tsjs?.apsPrebidRenderers?.['stripped-field-ad-id'];
    expect(entry).toEqual(
      expect.objectContaining({ adUnitCode: 'div-aps', renderer, markUsed: expect.any(Function) })
    );
    // The capability is scrubbed from the delivered bid after registration.
    expect(delivered.meta).not.toHaveProperty('trustedServerRenderer');
  });

  it('registers a distinct renderer for each of multiple APS bids on one imp', () => {
    installPrebidNpm();

    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    expect(bidResponseListener).toBeTypeOf('function');

    // Two APS bids for the same imp share a requestId; each built bid must carry
    // its own descriptor so neither registration is lost.
    const firstRenderer = { ...apsRenderer(), creativeId: 'cr-aps-first' };
    const secondRenderer = { ...apsRenderer(), creativeId: 'cr-aps-second' };
    const sharedBid = {
      impid: 'div-aps',
      price: 1.0,
      width: 300,
      height: 250,
      seat: 'aps',
      adomain: [],
    };
    const built = auctionBidsToPrebidBids(
      [
        { ...sharedBid, renderer: firstRenderer, creativeId: 'cr-aps-first' },
        { ...sharedBid, renderer: secondRenderer, creativeId: 'cr-aps-second' },
      ],
      [{ adUnitCode: 'div-aps', bidId: 'req-shared' }],
      true
    );
    expect(built).toHaveLength(2);

    for (const [index, bid] of built.entries()) {
      bidResponseListener!({
        adapterCode: 'trustedServer',
        bidderCode: 'aps',
        adId: `shared-imp-ad-id-${index}`,
        adUnitCode: 'div-aps',
        ttl: 300,
        requestId: bid.requestId,
        meta: bid.meta,
      });
    }

    const registry = testWindow.tsjs?.apsPrebidRenderers;
    expect(registry?.['shared-imp-ad-id-0']).toEqual(
      expect.objectContaining({ renderer: firstRenderer })
    );
    expect(registry?.['shared-imp-ad-id-1']).toEqual(
      expect.objectContaining({ renderer: secondRenderer })
    );
  });

  it('does not register anything for a stripped bid that carries no meta descriptor', () => {
    installPrebidNpm();

    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    expect(bidResponseListener).toBeTypeOf('function');

    // First bid registers through the surviving custom-field path.
    bidResponseListener!({
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'surviving-field-ad-id',
      adUnitCode: 'div-aps',
      ttl: 300,
      requestId: 'req-reused',
      trustedServerRenderer: apsRenderer(),
    });
    expect(testWindow.tsjs?.apsPrebidRenderers?.['surviving-field-ad-id']).toBeDefined();

    // A later field-stripped bid reusing the same requestId has no descriptor of its
    // own, so no stale renderer may be registered for it.
    bidResponseListener!({
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'reused-request-ad-id',
      adUnitCode: 'div-aps',
      ttl: 300,
      requestId: 'req-reused',
      meta: { advertiserDomains: [] },
    });
    expect(testWindow.tsjs?.apsPrebidRenderers?.['reused-request-ad-id']).toBeUndefined();
  });

  it('registers and scrubs on bidAccepted before later events can observe the descriptor', () => {
    installPrebidNpm();

    const bidAcceptedListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidAccepted'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    expect(bidAcceptedListener).toBeTypeOf('function');
    expect(bidResponseListener).toBeTypeOf('function');

    const renderer = apsRenderer();
    const [built] = auctionBidsToPrebidBids(
      [
        {
          impid: 'div-aps',
          renderer,
          price: 1.0,
          width: 300,
          height: 250,
          seat: 'aps',
          creativeId: 'cr-aps',
          adomain: [],
        },
      ],
      [{ adUnitCode: 'div-aps', bidId: 'req-accepted' }],
      true
    );

    // Prebid emits bidAccepted and bidResponse with the same in-place-mutated
    // bid object; the bidAccepted pass must register and scrub both carriers.
    const accepted: Record<string, unknown> = {
      ...built,
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'accepted-ad-id',
      adUnitCode: 'div-aps',
    };
    bidAcceptedListener!(accepted);

    expect(testWindow.tsjs?.apsPrebidRenderers?.['accepted-ad-id']).toEqual(
      expect.objectContaining({ adUnitCode: 'div-aps', renderer })
    );
    expect(accepted).not.toHaveProperty('trustedServerRenderer');
    expect(accepted.meta).not.toHaveProperty('trustedServerRenderer');

    // The later bidResponse pass sees the already-scrubbed object and no-ops.
    const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => {});
    bidResponseListener!(accepted);
    expect(testWindow.tsjs?.apsPrebidRenderers?.['accepted-ad-id']).toEqual(
      expect.objectContaining({ renderer })
    );
    expect(warnSpy).not.toHaveBeenCalled();
  });

  it('tolerates a non-object meta value on the bid', () => {
    installPrebidNpm();

    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    expect(bidResponseListener).toBeTypeOf('function');

    // A module overwrote meta with a string and there is no top-level field:
    // nothing registers and nothing throws.
    bidResponseListener!({
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'corrupt-meta-ad-id',
      adUnitCode: 'div-aps',
      ttl: 300,
      meta: 'corrupted',
    });
    expect(testWindow.tsjs?.apsPrebidRenderers?.['corrupt-meta-ad-id']).toBeUndefined();

    // With a surviving top-level field the corrupt meta must not block registration.
    bidResponseListener!({
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'corrupt-meta-with-field-ad-id',
      adUnitCode: 'div-aps',
      ttl: 300,
      meta: 'corrupted',
      trustedServerRenderer: apsRenderer(),
    });
    expect(testWindow.tsjs?.apsPrebidRenderers?.['corrupt-meta-with-field-ad-id']).toBeDefined();
  });

  it('does not register malformed or non-trusted APS renderer capabilities', () => {
    const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => {});
    installPrebidNpm();

    const bidResponseListener = mockOnEvent.mock.calls.find(
      ([eventName]) => eventName === 'bidResponse'
    )?.[1] as ((bid: Record<string, unknown>) => void) | undefined;
    const malformedBid: Record<string, unknown> = {
      adapterCode: 'trustedServer',
      bidderCode: 'aps',
      adId: 'malformed-ad-id',
      adUnitCode: 'div-aps',
      ttl: 300,
      trustedServerRenderer: { ...apsRenderer(), aaxResponse: 'invalid' },
    };
    bidResponseListener!(malformedBid);
    bidResponseListener!({
      adapterCode: 'publisherAdapter',
      bidderCode: 'aps',
      adId: 'foreign-ad-id',
      adUnitCode: 'div-aps',
      trustedServerRenderer: apsRenderer(),
    });

    expect(testWindow.tsjs?.apsPrebidRenderers?.['malformed-ad-id']).toBeUndefined();
    expect(testWindow.tsjs?.apsPrebidRenderers?.['foreign-ad-id']).toBeUndefined();
    expect(malformedBid).not.toHaveProperty('trustedServerRenderer');
    expect(warnSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] rejected APS renderer capability that failed registration'
    );
  });

  it('calls setConfig with debug=false by default', () => {
    installPrebidNpm();

    expect(mockSetConfig).toHaveBeenCalledWith(expect.objectContaining({ debug: false }));
  });

  it('respects custom config values', () => {
    installPrebidNpm({
      endpoint: '/custom/auction',
      timeout: 2000,
      debug: true,
    });

    expect(mockSetConfig).toHaveBeenCalledWith(
      expect.objectContaining({ debug: true, bidderTimeout: 2000 })
    );
  });

  it('leaves processing the queue to the publisher bundle', () => {
    const callback = vi.fn();
    mockPbjs.que.push(callback);

    installPrebidNpm();

    expect(mockProcessQueue).not.toHaveBeenCalled();
    expect(callback).not.toHaveBeenCalled();
    expect(mockPbjs.que).toEqual([callback]);
  });

  it('keeps hooks added after installation on the original requestBids chain', () => {
    const hooks = new Set<() => void>();
    const original = Object.assign(
      vi.fn(() => hooks.forEach((hook) => hook())),
      {
        before: vi.fn((hook: () => void) => hooks.add(hook)),
        after: vi.fn((hook: () => void) => hooks.add(hook)),
        getHooks: vi.fn(() => [...hooks]),
        removeAll: vi.fn(() => hooks.clear()),
      }
    );
    mockPbjs.requestBids = original;
    installPrebidNpm();

    const wrapped = mockPbjs.requestBids as typeof original;
    const beforeHook = vi.fn();
    const afterHook = vi.fn();
    wrapped.before(beforeHook);
    wrapped.after(afterHook);
    expect(wrapped.getHooks()).toEqual([beforeHook, afterHook]);
    wrapped();

    expect(beforeHook).toHaveBeenCalledTimes(1);
    expect(afterHook).toHaveBeenCalledTimes(1);
    expect(original).toHaveBeenCalledTimes(1);
    expect(original.mock.contexts).toEqual([mockPbjs]);

    wrapped.removeAll();
    expect(wrapped.getHooks()).toEqual([]);
    expect(original.removeAll.mock.contexts).toEqual([original]);
  });

  it('leaves the public config APIs unchanged when no User IDs are managed', () => {
    const originalSetConfig = mockPbjs.setConfig;
    const originalMergeConfig = mockPbjs.mergeConfig;
    testWindow.__tcfapi = terminalCmp();

    installPrebidNpm();

    expect(mockPbjs.setConfig).toBe(originalSetConfig);
    expect(mockPbjs.mergeConfig).toBe(originalMergeConfig);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);
  });

  it('activates IAB GDPR consent before seeding managed User IDs', () => {
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();

    const consentCallIndex = mockSetConfig.mock.calls.findIndex(
      ([value]) => value?.consentManagement?.gdpr?.cmpApi === 'iab'
    );
    const managedCallIndex = mockSetConfig.mock.calls.findIndex(
      ([value]) => value?.userSync?.userIds
    );
    expect(consentCallIndex).toBeGreaterThanOrEqual(0);
    expect(mockSetConfig.mock.calls[consentCallIndex][0]).toEqual({
      consentManagement: { gdpr: { cmpApi: 'iab' } },
    });
    expect(consentCallIndex).toBeLessThan(managedCallIndex);
  });

  it('does not activate managed consent without a callable TCF API', () => {
    testWindow.__tcfapi = true;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);
  });

  it('defers managed User ID seeding until a late CMP installs __tcfapi', () => {
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);

    // An asynchronous CMP installs itself after the deferred shim ran.
    const cmp = terminalCmp();
    testWindow.__tcfapi = cmp;

    const consentCallIndex = mockSetConfig.mock.calls.findIndex(
      ([value]) => value?.consentManagement?.gdpr?.cmpApi === 'iab'
    );
    const managedCallIndex = mockSetConfig.mock.calls.findIndex(
      ([value]) => value?.userSync?.userIds
    );
    expect(consentCallIndex).toBeGreaterThanOrEqual(0);
    expect(consentCallIndex).toBeLessThan(managedCallIndex);
    expect(mockSetConfig.mock.calls[managedCallIndex][0].userSync.userIds).toEqual([
      EXPECTED_MANAGED_USER_ID,
    ]);
    expect(Object.getOwnPropertyDescriptor(testWindow, '__tcfapi')?.value).toBe(cmp);
  });

  it('keeps managed User IDs deferred across auctions when no CMP appears', () => {
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);

    mockPbjs.requestBids({ adUnits: [] });

    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall).toBeUndefined();
    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);
    mockPbjs.requestBids({ adUnits: [] });
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);
    testWindow.__tcfapi = terminalCmp();
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(true);
  });

  it('re-subscribes for consent when a silent CMP stub is replaced', () => {
    // A non-compliant stub accepts the subscription and never replays it to the
    // CMP that replaces it, so the outstanding wait can never settle.
    const stub = pendingCmp();
    testWindow.__tcfapi = stub.api;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();

    expect(stub.listenerCount()).toBe(1);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);

    // The same stub is still installed, so the wait stays open without churn.
    mockPbjs.requestBids({ adUnits: [] });
    expect(stub.listenerCount()).toBe(1);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);

    const cmp = terminalCmp();
    testWindow.__tcfapi = cmp;
    mockPbjs.requestBids({ adUnits: [] });

    expect(cmp).toHaveBeenCalledWith('addEventListener', 2, expect.any(Function));
    expect(stub.listenerCount()).toBe(1);
    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall?.[0].userSync.userIds).toEqual([EXPECTED_MANAGED_USER_ID]);
  });

  it('keeps waiting on a CMP that has answered once when the global is shadowed', () => {
    // A CMP that reports its UI is up is alive and still owns the wait. Another
    // script shadowing `window.__tcfapi` must not make the shim abandon it: the
    // real consent decision still arrives on that subscription, and its
    // listener id belongs to its own id space.
    const cmp = pendingCmp();
    testWindow.__tcfapi = cmp.api;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();
    cmp.answer({ eventStatus: 'cmpuishown' });
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);

    const shadow = pendingCmp();
    testWindow.__tcfapi = shadow.api;
    mockPbjs.requestBids({ adUnits: [] });

    expect(shadow.listenerCount()).toBe(0);
    expect(shadow.removed).toEqual([]);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);

    // The user answers the CMP that was there all along.
    cmp.answer();
    expect(cmp.removed).toEqual([1]);
    expect(shadow.removed).toEqual([]);
    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall?.[0].userSync.userIds).toEqual([EXPECTED_MANAGED_USER_ID]);
  });

  it('removes a delayed retired listener through its own CMP after replacement', () => {
    const oldCmp = pendingCmp();
    testWindow.__tcfapi = oldCmp.api;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    installPrebidNpm();

    const replacement = pendingCmp();
    const otherConsumer = vi.fn();
    // Each CMP assigns listener 1 independently. The replacement already has
    // another consumer before the shim subscribes to it.
    replacement.api('addEventListener', 2, otherConsumer);
    testWindow.__tcfapi = replacement.api;
    mockPbjs.requestBids({ adUnits: [] });
    expect(replacement.listenerCount()).toBe(2);

    oldCmp.answer();

    expect(oldCmp.removed).toEqual([1]);
    expect(oldCmp.listenerCount()).toBe(0);
    expect(replacement.removed).toEqual([]);
    expect(replacement.listenerCount()).toBe(2);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);

    replacement.answer();
    expect(otherConsumer).toHaveBeenCalledOnce();
    expect(replacement.removed).toEqual([2]);
    expect(replacement.listenerCount()).toBe(1);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(true);
  });

  it('cleans up replayed subscriptions through a forwarding bootstrap stub', () => {
    const cmp = pendingCmp();
    const queued: Parameters<typeof cmp.api>[] = [];
    let forwarding = false;
    const stub = vi.fn((...args: Parameters<typeof cmp.api>) => {
      if (forwarding) cmp.api(...args);
      else queued.push(args);
    });
    testWindow.__tcfapi = stub;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    installPrebidNpm();
    expect(queued).toHaveLength(1);

    forwarding = true;
    testWindow.__tcfapi = cmp.api;
    for (const args of queued) cmp.api(...args);
    mockPbjs.requestBids({ adUnits: [] });
    expect(cmp.listenerCount()).toBe(2);
    cmp.answer();

    expect(stub).toHaveBeenCalledWith('removeEventListener', 2, expect.any(Function), 1);
    expect(cmp.removed).toEqual([1, 2]);
    expect(cmp.listenerCount()).toBe(0);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(true);
  });

  it('refuses a shim installed over a CMP that is still asking the user', () => {
    // `gdprApplies: false` is the cheapest possible claim of no jurisdiction.
    // A script that installs it over a live CMP whose dialog is still on screen
    // must not be able to settle the wait and release the identity vendor.
    const cmp = pendingCmp();
    testWindow.__tcfapi = cmp.api;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();
    cmp.answer({ eventStatus: 'cmpuishown' });

    const outOfScopeShim = vi.fn(
      (
        command: string,
        _version?: number,
        callback?: (result: unknown, success: boolean) => void
      ) => {
        if (command === 'addEventListener') {
          callback?.({ gdprApplies: false, listenerId: 1 }, true);
        }
      }
    );
    testWindow.__tcfapi = outOfScopeShim;
    mockPbjs.requestBids({ adUnits: [] });

    expect(outOfScopeShim).not.toHaveBeenCalled();
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);
  });

  it('drops a managed User ID addressing a submodule an earlier entry claimed', () => {
    // `sharedIdSystem` answers to both names, so Prebid would register one
    // submodule and read only the first entry.
    const managedSharedId = { ...MANAGED_USER_ID, name: 'sharedId' };
    const managedPubCommonId = { ...MANAGED_USER_ID, name: 'pubCommonId' };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [managedSharedId, managedPubCommonId] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});

    installPrebidNpm();

    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall?.[0].userSync.userIds).toEqual([
      { ...EXPECTED_MANAGED_USER_ID, name: 'sharedId' },
    ]);
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] managed User ID "pubCommonId" addresses the same Prebid submodule as ' +
        '"sharedId"; dropping it because Prebid would read only the first entry'
    );
  });

  it('keeps managed User IDs that address different submodules', () => {
    const managedSharedId = { ...MANAGED_USER_ID, name: 'sharedId' };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID, managedSharedId] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();

    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall?.[0].userSync.userIds).toEqual([
      EXPECTED_MANAGED_USER_ID,
      { ...EXPECTED_MANAGED_USER_ID, name: 'sharedId' },
    ]);
  });

  it.each(['setConfig', 'mergeConfig'] as const)(
    'seeds deferred IDs after publisher %s supplies TCF configuration',
    (method) => {
      testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
      let consent: unknown = undefined;
      mockGetConfig.mockImplementation((key?: string) => {
        if (key === 'consentManagement') return consent;
        if (key === 'userSync.userIds') return [];
        return undefined;
      });
      installPrebidNpm();
      expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);
      consent = { gdpr: { cmpApi: 'static', consentData: { gdprApplies: false } } };
      mockPbjs[method]({ consentManagement: consent });
      expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(true);
    }
  );

  it.each([false, true])(
    'preserves publisher userSync and autoRefresh=%s when seeding late IDs',
    (autoRefresh) => {
      testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
      const userSync = { userIds: [], auctionDelay: 300, syncEnabled: false, autoRefresh };
      mockGetConfig.mockImplementation((key?: string) => {
        if (key === 'userSync.userIds') return [];
        if (key === 'userSync') return userSync;
        return undefined;
      });
      installPrebidNpm();
      testWindow.__tcfapi = terminalCmp();
      const seeds = mockSetConfig.mock.calls.filter(([value]) => value?.userSync?.userIds);
      expect(seeds[0][0].userSync).toEqual({
        ...userSync,
        userIds: [EXPECTED_MANAGED_USER_ID],
        autoRefresh: true,
      });
      expect(seeds.at(-1)?.[0].userSync).toEqual({
        ...userSync,
        userIds: [EXPECTED_MANAGED_USER_ID],
      });
      expect(seeds).toHaveLength(autoRefresh ? 1 : 2);
    }
  );

  it('seeds IDs with existing publisher TCF configuration even without a CMP API', () => {
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') return { cmpApi: 'static', consentData: {} };
      if (key === 'userSync.userIds') return [];
      return undefined;
    });
    installPrebidNpm();
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(true);
    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);
  });

  it('keeps IDs deferred when the CMP property cannot be watched', () => {
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    const defineProperty = Object.defineProperty;
    const spy = vi.spyOn(Object, 'defineProperty').mockImplementation((target, key, descriptor) => {
      if (target === testWindow && key === '__tcfapi') throw new Error('unwatchable');
      return defineProperty(target, key, descriptor);
    });
    try {
      installPrebidNpm();
      mockPbjs.requestBids({ adUnits: [] });
      expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);
    } finally {
      spy.mockRestore();
    }
  });

  it('leaves a legacy top-level TCF consent configuration to the publisher', () => {
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') {
        return { cmpApi: 'static', consentData: { tcString: 'example' } };
      }
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    installPrebidNpm();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);
  });

  it('activates managed GDPR consent alongside a publisher USP namespace', () => {
    const usp = { cmpApi: 'iab' };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') return { usp };
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    installPrebidNpm();

    expect(mockSetConfig).toHaveBeenCalledWith({
      consentManagement: { usp, gdpr: { cmpApi: 'iab' } },
    });
  });

  it('retires automatic IAB consent when a late setConfig uses the legacy TCF shape', () => {
    const publisherConsent = { cmpApi: 'static', consentData: { tcString: 'example' } };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    installPrebidNpm();
    mockSetConfig.mockClear();

    mockPbjs.setConfig({ consentManagement: publisherConsent });

    expect(mockSetConfig.mock.calls[0][0]).toEqual({
      consentManagement: { gdpr: { enabled: false } },
    });
    expect(mockSetConfig.mock.calls[1][0]).toEqual({ consentManagement: publisherConsent });
  });

  it('drops the automatic gdpr namespace when a merge uses the legacy TCF shape', () => {
    const publisherConsent = { cmpApi: 'static', consentData: { tcString: 'example' } };
    let retired = false;
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') {
        // After retirement Prebid's deep merge still carries the namespace.
        return retired ? { ...publisherConsent, gdpr: { enabled: false } } : undefined;
      }
      if (key === 'userSync.userIds') return [];
      return undefined;
    });
    installPrebidNpm();
    mockSetConfig.mockClear();
    mockMergeConfig.mockClear();
    retired = true;

    mockPbjs.mergeConfig({ consentManagement: publisherConsent });

    expect(mockMergeConfig).toHaveBeenCalledWith({ consentManagement: publisherConsent });
    const consentCalls = mockSetConfig.mock.calls.filter(([value]) => value?.consentManagement);
    expect(consentCalls[0]?.[0]).toEqual({
      consentManagement: { ...publisherConsent, gdpr: { enabled: false } },
    });
    expect(consentCalls.at(-1)?.[0]).toEqual({ consentManagement: publisherConsent });
    expect(consentCalls.at(-1)?.[0].consentManagement).not.toHaveProperty('gdpr');
  });

  it('preserves sibling consent settings when activating managed GDPR consent', () => {
    const gpp = { cmpApi: 'iab', timeout: 750 };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') return { gpp };
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    installPrebidNpm();

    expect(mockSetConfig).toHaveBeenCalledWith({
      consentManagement: { gpp, gdpr: { cmpApi: 'iab' } },
    });
  });

  it.each([
    ['an object', { cmpApi: 'static', timeout: 123 }],
    ['null', null],
    ['false', false],
  ])('preserves an effective publisher-owned GDPR value when it is %s', (_label, gdpr) => {
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') return { gdpr };
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    installPrebidNpm();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);
  });

  it.each([
    ['null', null],
    ['false', false],
    ['a string', 'invalid'],
    ['an array', []],
  ])('does not replace unsafe effective consent state when it is %s', (_label, consent) => {
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') return consent;
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    installPrebidNpm();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] effective consentManagement configuration is not mergeable'
    );
  });

  it('does not replace consent state when reading it throws', () => {
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') throw new Error('example consent accessor failure');
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    installPrebidNpm();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] effective consentManagement configuration could not be read',
      expect.any(Error)
    );
  });

  it('does not break installation when effective consent property access throws', () => {
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
    const hostileConsent = new Proxy(
      {},
      {
        getOwnPropertyDescriptor() {
          throw new Error('example consent property trap');
        },
      }
    );
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') return hostileConsent;
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    expect(() => installPrebidNpm()).not.toThrow();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.consentManagement)).toBe(false);
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] effective consentManagement configuration could not be inspected',
      expect.any(Error)
    );
  });

  it('lets queued and late publisher consent configuration retain precedence', () => {
    const queuedConsent = { gdpr: { cmpApi: 'static', timeout: 321 } };
    const lateConsent = { gdpr: null };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    mockPbjs.que = [() => mockPbjs.setConfig({ consentManagement: queuedConsent })];

    installPrebidNpm();
    runPublisherQueue();
    mockPbjs.mergeConfig({ consentManagement: lateConsent });

    expect(mockSetConfig).toHaveBeenCalledWith({ consentManagement: queuedConsent });
    expect(mockMergeConfig).toHaveBeenCalledWith({ consentManagement: lateConsent });
    expect(
      mockSetConfig.mock.calls.filter(([value]) => value?.consentManagement?.gdpr?.cmpApi === 'iab')
    ).toHaveLength(1);
  });

  it('retires automatic IAB consent before late setConfig takes GDPR ownership', () => {
    const publisherConsent = { gdpr: { cmpApi: 'static', consentData: { tcString: 'example' } } };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    installPrebidNpm();
    mockSetConfig.mockClear();

    mockPbjs.setConfig({ consentManagement: publisherConsent });

    expect(mockSetConfig.mock.calls).toEqual([
      [{ consentManagement: { gdpr: { enabled: false } } }],
      [{ consentManagement: publisherConsent }],
    ]);
  });

  it('retires automatic IAB consent once before mergeConfig takes GDPR ownership', () => {
    const publisherGdpr = { cmpApi: 'static', consentData: { tcString: 'example' } };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    installPrebidNpm();
    mockSetConfig.mockClear();
    mockMergeConfig.mockClear();

    mockPbjs.mergeConfig({ consentManagement: { gdpr: publisherGdpr } });
    mockPbjs.mergeConfig({ consentManagement: { gdpr: { timeout: 500 } } });

    expect(mockSetConfig).toHaveBeenCalledTimes(3);
    expect(mockSetConfig.mock.calls[0]).toEqual([
      { consentManagement: { gdpr: { enabled: false } } },
    ]);
    expect(mockMergeConfig.mock.calls[0][0]).toEqual({
      consentManagement: { gdpr: { ...publisherGdpr, enabled: true } },
    });
    expect(mockMergeConfig.mock.calls[1][0]).toEqual({
      consentManagement: { gdpr: { timeout: 500 } },
    });
  });

  it('does not replace unknown consent siblings when retirement state cannot be read', () => {
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
    const publisherConsent = { gdpr: { cmpApi: 'static', consentData: { tcString: 'example' } } };
    let failConsentRead = false;
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement' && failConsentRead) {
        throw new Error('example late consent read failure');
      }
      if (key === 'userSync.userIds') return [];
      return undefined;
    });
    installPrebidNpm();
    mockSetConfig.mockClear();
    mockMergeConfig.mockClear();
    failConsentRead = true;

    mockPbjs.mergeConfig({ consentManagement: publisherConsent });

    expect(mockSetConfig).toHaveBeenCalledTimes(1);
    expect(mockMergeConfig).toHaveBeenCalledWith({ consentManagement: publisherConsent });
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] effective consentManagement configuration could not be read',
      expect.any(Error)
    );
  });

  it('restores merged GDPR activation without probing a missing enabled descriptor', () => {
    const publisherGdpr = new Proxy(
      { cmpApi: 'static', consentData: { tcString: 'example' } },
      {
        getOwnPropertyDescriptor(target, property) {
          if (property === 'enabled') throw new Error('example enabled descriptor trap');
          return Reflect.getOwnPropertyDescriptor(target, property);
        },
      }
    );
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    installPrebidNpm();
    mockMergeConfig.mockClear();

    expect(() =>
      mockPbjs.mergeConfig({ consentManagement: { gdpr: publisherGdpr } })
    ).not.toThrow();

    expect(mockMergeConfig.mock.calls[0][0]).toEqual({
      consentManagement: {
        gdpr: {
          cmpApi: 'static',
          consentData: { tcString: 'example' },
          enabled: true,
        },
      },
    });
  });

  it('does not clean up before a merge whose enabled getter cannot be inspected', () => {
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
    const publisherGdpr = new Proxy(
      { cmpApi: 'static', consentData: { tcString: 'example' } },
      {
        get(target, property, receiver) {
          if (property === 'enabled') throw new Error('example enabled getter trap');
          return Reflect.get(target, property, receiver);
        },
      }
    );
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    installPrebidNpm();
    mockSetConfig.mockClear();
    mockMergeConfig.mockClear();

    mockPbjs.mergeConfig({ consentManagement: { gdpr: publisherGdpr } });

    expect(mockSetConfig).toHaveBeenCalledTimes(1);
    expect(mockMergeConfig).toHaveBeenCalledWith({
      consentManagement: { gdpr: publisherGdpr },
    });
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] publisher consentManagement merge could not be normalized',
      expect.any(Error)
    );
  });

  it('completes ownership transfer when cleanup throws after applying disabled state', () => {
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
    const publisherGdpr = { cmpApi: 'static', consentData: { tcString: 'example' } };
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );
    installPrebidNpm();
    mockSetConfig.mockClear();
    mockMergeConfig.mockClear();
    mockSetConfig.mockImplementation((config: { consentManagement?: { gdpr?: unknown } }) => {
      if ((config.consentManagement?.gdpr as { enabled?: unknown })?.enabled === false) {
        throw new Error('example cleanup subscriber failure');
      }
    });

    mockPbjs.mergeConfig({ consentManagement: { gdpr: publisherGdpr } });
    mockPbjs.mergeConfig({ consentManagement: { gdpr: { timeout: 500 } } });

    expect(
      mockSetConfig.mock.calls.filter(
        ([config]) => config.consentManagement?.gdpr?.enabled === false
      )
    ).toHaveLength(1);
    expect(mockMergeConfig.mock.calls[0][0]).toEqual({
      consentManagement: { gdpr: { ...publisherGdpr, enabled: true } },
    });
    expect(mockMergeConfig.mock.calls[1][0]).toEqual({
      consentManagement: { gdpr: { timeout: 500 } },
    });
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] automatic IAB consent listener could not be retired',
      expect.any(Error)
    );
  });

  it('preserves effective User ID entries and replaces identityLink exactly once', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds'
        ? [
            { name: 'sharedId', storage: { name: '_sharedid' } },
            { name: 'identityLink', params: { pid: 'publisher-value' } },
            { name: 'identityLink', params: { pid: 'duplicate-value' } },
          ]
        : {}
    );
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };

    installPrebidNpm();

    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall?.[0]).toEqual({
      userSync: {
        userIds: [{ name: 'sharedId', storage: { name: '_sharedid' } }, EXPECTED_MANAGED_USER_ID],
      },
    });
    expect(
      managedCall?.[0].userSync.userIds.filter(
        (entry: { name?: string }) => entry.name === 'identityLink'
      )
    ).toHaveLength(1);
  });

  it('filters a case-variant publisher entry that Prebid would match to the managed module', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    // Prebid matches submodule names case-insensitively and takes the first
    // matching entry, so a retained `IdentityLink` ahead of the managed
    // `identityLink` would win and silently defeat operator ownership.
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds'
        ? [
            { name: 'sharedId', storage: { name: '_sharedid' } },
            { name: 'IdentityLink', params: { pid: 'publisher-value' } },
            { name: 'IDENTITYLINK', params: { pid: 'shouting-value' } },
          ]
        : {}
    );
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };

    installPrebidNpm();

    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall?.[0]).toEqual({
      userSync: {
        userIds: [{ name: 'sharedId', storage: { name: '_sharedid' } }, EXPECTED_MANAGED_USER_ID],
      },
    });
    expect(
      managedCall?.[0].userSync.userIds.filter(
        (entry: { name?: string }) => entry.name?.toLowerCase() === 'identitylink'
      )
    ).toEqual([EXPECTED_MANAGED_USER_ID]);
  });

  it('filters a publisher entry naming a managed module by its Prebid alias', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    // `sharedIdSystem` declares `aliasName: 'pubCommonId'`, and Prebid resolves
    // an entry to a submodule on either spelling. A retained `pubCommonId`
    // would sit ahead of the managed `sharedId` and win.
    const managedSharedId = {
      name: 'sharedId',
      storage: { type: 'cookie' as const, name: '_ts_sid' },
    };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds'
        ? [
            { name: 'id5Id', params: { partner: 1 } },
            { name: 'pubCommonId', storage: { name: '_publisher_pubcid' } },
          ]
        : {}
    );
    testWindow.__tsjs_prebid = { managedUserIds: [managedSharedId] };

    installPrebidNpm();

    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall?.[0].userSync.userIds).toEqual([
      { name: 'id5Id', params: { partner: 1 } },
      managedSharedId,
    ]);
  });

  it('removes a retired consent subscription once the CMP finally answers', () => {
    // The listener id only arrives with a callback, so a subscription retired
    // before the CMP's first event can only be removed on that event. Skipping
    // it would leave the CMP holding a dead listener for the page lifetime.
    const cmp = pendingCmp();
    testWindow.__tcfapi = cmp.api;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    let consent: unknown = undefined;
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') return consent;
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    installPrebidNpm();
    expect(cmp.listenerCount(), 'should subscribe and wait').toBe(1);
    expect(cmp.removed).toEqual([]);

    // Publisher consent configuration claims ownership before the CMP answers.
    consent = { gdpr: { cmpApi: 'static', consentData: { gdprApplies: false } } };
    mockPbjs.setConfig({ consentManagement: consent });
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(true);

    cmp.answer();

    expect(cmp.removed, 'should remove the subscription it could not remove earlier').toEqual([1]);
  });

  it('subscribes again after the CMP refuses a consent subscription', () => {
    // A refusal is not a consent decision and not final either. Leaving the
    // wait armed would defer managed IDs for the page lifetime with no path
    // back, even once a working CMP replaces a stub.
    const refusing = pendingCmp();
    testWindow.__tcfapi = refusing.api;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [] : undefined
    );

    installPrebidNpm();
    refusing.refuse();
    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);

    // The stub gives way to a CMP that answers; an auction rechecks discovery.
    testWindow.__tcfapi = terminalCmp();
    mockPbjs.requestBids({ adUnits: [] });

    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(true);
  });

  it('normalizes a later case-variant publisher identityLink update', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    installPrebidNpm();

    mockPbjs.setConfig({
      userSync: {
        userIds: [
          { name: 'id5Id', params: { partner: 1 } },
          { name: 'IdentityLink', params: { pid: 'publisher-value' } },
        ],
      },
    });

    expect(mockSetConfig.mock.calls.at(-1)?.[0].userSync.userIds).toEqual([
      { name: 'id5Id', params: { partner: 1 } },
      EXPECTED_MANAGED_USER_ID,
    ]);
  });

  it('retires the late-CMP watch once publisher consent configuration seeds the IDs', () => {
    // No CMP ever appears, so seeding resolves through publisher consent
    // configuration. The accessor pair installed for that wait must not outlive
    // it, or `window.__tcfapi` stays accessor-typed for the page lifetime.
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    let consent: unknown = undefined;
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'consentManagement') return consent;
      if (key === 'userSync.userIds') return [];
      return undefined;
    });

    installPrebidNpm();
    expect(Object.getOwnPropertyDescriptor(testWindow, '__tcfapi')?.get).toBeTypeOf('function');

    consent = { gdpr: { cmpApi: 'static', consentData: { gdprApplies: false } } };
    mockPbjs.setConfig({ consentManagement: consent });

    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(true);
    expect(
      Object.getOwnPropertyDescriptor(testWindow, '__tcfapi'),
      'should leave no watched property behind'
    ).toBeUndefined();

    // A CMP that arrives afterwards lands as a plain own value.
    const cmp = vi.fn();
    testWindow.__tcfapi = cmp;
    expect(Object.getOwnPropertyDescriptor(testWindow, '__tcfapi')?.value).toBe(cmp);
  });

  it('drops malformed effective User ID state and installs the managed entry', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [null, 'invalid', {}, { name: '' }, { name: 'sharedId' }] : {}
    );
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };

    expect(() => installPrebidNpm()).not.toThrow();

    const managedCall = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(managedCall?.[0].userSync.userIds).toEqual([
      { name: 'sharedId' },
      EXPECTED_MANAGED_USER_ID,
    ]);
  });

  it('normalizes queued User ID config before a queued auction observes it', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    let observedUserIds: unknown;
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockPbjs.que = [
      () =>
        mockPbjs.setConfig({
          userSync: {
            syncDelay: 50,
            userIds: [
              { name: 'sharedId' },
              { name: 'identityLink', params: { pid: 'publisher-value' } },
            ],
          },
          auctionOptions: { suppressStaleRender: true },
        }),
      () => {
        observedUserIds = mockSetConfig.mock.calls.at(-1)?.[0]?.userSync?.userIds;
      },
    ];
    installPrebidNpm();
    runPublisherQueue();

    expect(observedUserIds).toEqual([{ name: 'sharedId' }, EXPECTED_MANAGED_USER_ID]);
    const queuedConfig = mockSetConfig.mock.calls.at(-1)?.[0];
    expect(queuedConfig.userSync.syncDelay).toBe(50);
    expect(queuedConfig.auctionOptions).toEqual({ suppressStaleRender: true });
  });

  it('normalizes publisher identityLink updates after installation', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    installPrebidNpm();

    mockPbjs.setConfig({
      userSync: {
        userIds: [
          { name: 'id5Id', params: { partner: 1 } },
          { name: 'identityLink', params: { pid: 'publisher-value' } },
        ],
      },
    });

    expect(mockSetConfig.mock.calls.at(-1)?.[0].userSync.userIds).toEqual([
      { name: 'id5Id', params: { partner: 1 } },
      EXPECTED_MANAGED_USER_ID,
    ]);
  });

  it('normalizes queued identityLink updates made through mergeConfig', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockPbjs.que = [
      () =>
        mockPbjs.mergeConfig({
          userSync: {
            userIds: [
              { name: 'sharedId' },
              { name: 'identityLink', params: { pid: 'publisher-value' } },
            ],
          },
        }),
    ];
    installPrebidNpm();
    runPublisherQueue();

    expect(mockMergeConfig.mock.calls.at(-1)?.[0].userSync.userIds).toEqual([
      { name: 'sharedId' },
      EXPECTED_MANAGED_USER_ID,
    ]);
  });

  it('normalizes late identityLink updates made through mergeConfig', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    installPrebidNpm();

    mockPbjs.mergeConfig({
      userSync: {
        userIds: [
          { name: 'id5Id', params: { partner: 1 } },
          { name: 'identityLink', params: { pid: 'publisher-value' } },
        ],
      },
    });

    expect(mockMergeConfig.mock.calls.at(-1)?.[0].userSync.userIds).toEqual([
      { name: 'id5Id', params: { partner: 1 } },
      EXPECTED_MANAGED_USER_ID,
    ]);
  });

  it('passes unrelated publisher configuration through by reference', () => {
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    installPrebidNpm();
    const publisherConfig = { priceGranularity: 'medium', userSync: { syncDelay: 50 } };

    mockPbjs.setConfig(publisherConfig);

    expect(mockSetConfig.mock.calls.at(-1)?.[0]).toBe(publisherConfig);
  });

  it('does not stack the managed User ID config wrappers across shim reinstallations', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    installPrebidNpm();
    const managedSetConfig = mockPbjs.setConfig;
    const managedMergeConfig = mockPbjs.mergeConfig;
    delete testWindow.__tsjsPrebidShimInstalled;

    installPrebidNpm();

    expect(mockPbjs.setConfig).toBe(managedSetConfig);
    expect(mockPbjs.mergeConfig).toBe(managedMergeConfig);
    mockPbjs.setConfig({ userSync: { userIds: [] } });
    expect(mockSetConfig.mock.calls.at(-1)?.[0].userSync.userIds).toEqual([
      EXPECTED_MANAGED_USER_ID,
    ]);
  });

  it.each(['registerBidAdapter', 'requestBids', 'setConfig', 'getConfig'] as const)(
    'declines installation before any mutation when %s is missing',
    (api) => {
      const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
      const original = mockPbjs[api];
      const originalMergeConfig = mockPbjs.mergeConfig;
      testWindow.__tcfapi = terminalCmp();
      testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
      Reflect.deleteProperty(mockPbjs, api);

      try {
        installPrebidNpm();

        expect(mockRegisterBidAdapter).not.toHaveBeenCalled();
        expect(mockSetConfig).not.toHaveBeenCalled();
        expect(mockPbjs.mergeConfig).toBe(originalMergeConfig);
        expect(testWindow.__tcfapi).not.toHaveBeenCalled();
        expect(testWindow.__tsjsPrebidShimInstalled).toBeUndefined();
        expect(errorSpy).toHaveBeenCalledWith(
          `[tsjs-prebid] window.pbjs is missing required Prebid APIs: ${api}`
        );
      } finally {
        Reflect.set(mockPbjs, api, original);
      }
    }
  );

  it('does not publish readiness or wrap requestBids before configuration succeeds', () => {
    mockSetConfig.mockImplementationOnce(() => {
      expect(testWindow.__tsjsPrebidShimInstalled).toBeUndefined();
      throw new Error('fixture config failure');
    });

    expect(() => installPrebidNpm()).toThrow('fixture config failure');
    expect(mockPbjs.requestBids).toBe(mockRequestBids);
    expect(testWindow.__tsjsPrebidShimInstalled).toBeUndefined();
  });

  it('continues installation when reading effective User ID entries throws', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    mockGetConfig.mockImplementation((key?: string) => {
      if (key === 'userSync.userIds') throw new Error('example User ID accessor failure');
      return undefined;
    });

    expect(() => installPrebidNpm()).not.toThrow();

    expect(mockSetConfig.mock.calls.some(([value]) => value?.userSync?.userIds)).toBe(false);
    expect(mockRegisterBidAdapter).toHaveBeenCalledTimes(1);
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] effective User ID entries could not be read; managed User ID entries not seeded',
      expect.any(Error)
    );

    // The wrappers remain installed even when the initial seed read fails.
    mockPbjs.setConfig({ userSync: { userIds: [{ name: 'sharedId' }] } });
    expect(mockSetConfig.mock.calls.at(-1)?.[0].userSync.userIds).toEqual([
      { name: 'sharedId' },
      EXPECTED_MANAGED_USER_ID,
    ]);
  });

  it('passes the publisher config through when normalization throws', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    const errorSpy = vi.spyOn(log, 'error').mockImplementation(() => {});
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    installPrebidNpm();
    const hostileConfig = {
      userSync: {
        get userIds(): never {
          throw new Error('example accessor failure');
        },
      },
    };

    mockPbjs.setConfig(hostileConfig as unknown as Parameters<typeof mockPbjs.setConfig>[0]);

    expect(mockSetConfig.mock.calls.at(-1)?.[0]).toBe(hostileConfig);
    expect(errorSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] managed User ID entries could not be normalized',
      expect.any(Error)
    );
  });

  it('hands Prebid a distinct managed entry object per normalization', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
    installPrebidNpm();

    mockPbjs.setConfig({ userSync: { userIds: [] } });
    const first = mockSetConfig.mock.calls.at(-1)?.[0].userSync.userIds[0];
    mockPbjs.setConfig({ userSync: { userIds: [] } });
    const second = mockSetConfig.mock.calls.at(-1)?.[0].userSync.userIds[0];

    expect(first).toEqual(EXPECTED_MANAGED_USER_ID);
    expect(second).toEqual(EXPECTED_MANAGED_USER_ID);
    expect(second).not.toBe(first);
  });

  it('isolates nested managed params from Prebid and from later normalizations', () => {
    // Managed seeding waits for a settled CMP result; this CMP answers.
    testWindow.__tcfapi = terminalCmp();
    // Prebid keeps the entry it receives as `submodule.config` for the life of
    // the page. A shallow copy would leave nested params shared with
    // window.__tsjs_prebid and with every other entry built from it.
    const nestedManagedUserId = {
      name: 'identityLink',
      params: { pid: '999', ext: { segments: ['a'] } },
    };
    testWindow.__tsjs_prebid = { managedUserIds: [nestedManagedUserId] };
    installPrebidNpm();

    mockPbjs.setConfig({ userSync: { userIds: [] } });
    const first = mockSetConfig.mock.calls.at(-1)?.[0].userSync.userIds[0];
    mockPbjs.setConfig({ userSync: { userIds: [] } });
    const second = mockSetConfig.mock.calls.at(-1)?.[0].userSync.userIds[0];

    // Simulate Prebid mutating the configuration it retained.
    (first.params.ext as { segments: string[] }).segments.push('mutated');

    expect(second.params.ext).toEqual({ segments: ['a'] });
    expect(nestedManagedUserId.params.ext.segments).toEqual(['a']);
  });

  it.each(['userId', 'consentManagementTcf', 'tcfControl', 'identityLinkIdSystem'])(
    'does not modify consent or publisher User ID config without %s',
    (missing) => {
      mockPbjs.installedModules = INSTALLED_MODULES.filter((module) => module !== missing);
      const publisherConfig = {
        userSync: { userIds: [{ name: 'identityLink', params: { pid: 'publisher' } }] },
      };
      testWindow.__tcfapi = terminalCmp();
      testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
      const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => {});

      installPrebidNpm();

      expect(mockSetConfig).toHaveBeenCalledExactlyOnceWith({ debug: false });
      expect(testWindow.__tcfapi).not.toHaveBeenCalled();
      expect(mockPbjs.setConfig).toBe(mockSetConfig);
      expect(mockPbjs.mergeConfig).toBe(mockMergeConfig);
      mockPbjs.setConfig(publisherConfig);
      expect(mockSetConfig.mock.calls.at(-1)?.[0]).toBe(publisherConfig);
      expect(warnSpy).toHaveBeenCalledWith(expect.stringContaining(missing));
    }
  );

  it('manages only verified providers and leaves private publisher User IDs alone', () => {
    const sharedIdAlias = { ...MANAGED_USER_ID, name: 'PUBCOMMONID' };
    const unknown = { ...MANAGED_USER_ID, name: 'privatePublisherId' };
    const publisherIds = [
      { name: 'sharedId' },
      { name: 'identityLink', params: { pid: 'publisher' } },
      { name: 'privatePublisherId', params: { pid: 'publisher' } },
    ];
    mockPbjs.installedModules = INSTALLED_MODULES.filter(
      (module) => module !== 'identityLinkIdSystem'
    );
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? publisherIds : undefined
    );
    testWindow.__tcfapi = terminalCmp();
    testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID, sharedIdAlias, unknown] };
    const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => {});

    installPrebidNpm();

    const seed = mockSetConfig.mock.calls.find(([value]) => value?.userSync?.userIds);
    expect(seed?.[0].userSync.userIds).toEqual([...publisherIds.slice(1), sharedIdAlias]);
    expect(testWindow.__tsjs_prebid_diagnostics?.userIdModules).toEqual({
      includedModules: ['userId', 'sharedIdSystem'],
      configuredUserIdNames: ['identityLink', 'privatePublisherId', 'sharedId'],
      missingConfiguredUserIdNames: ['identityLink'],
    });
    expect(warnSpy).toHaveBeenCalledWith(
      '[tsjs-prebid] skipping managed User ID "privatePublisherId"; no known Prebid module'
    );
  });

  it('reports installed User ID modules without inferring bidder or analytics codes', () => {
    mockPbjs.installedModules = [
      ...INSTALLED_MODULES,
      'exampleBidAdapter',
      'exampleAnalyticsAdapter',
    ];
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [{ name: 'PubCommonId' }] : undefined
    );

    installPrebidNpm();

    expect(testWindow.__tsjs_prebid_diagnostics?.userIdModules).toEqual({
      includedModules: ['userId', 'sharedIdSystem', 'identityLinkIdSystem'],
      configuredUserIdNames: ['PubCommonId'],
      missingConfiguredUserIdNames: [],
    });
  });

  it('refreshes late User ID config without repeating missing-module warnings', () => {
    installPrebidNpm();
    mockGetConfig.mockImplementation((key?: string) =>
      key === 'userSync.userIds' ? [{ name: 'sharedId' }, { name: 'pairId' }] : {}
    );
    const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => {});

    mockPbjs.requestBids({ adUnits: [] });
    mockPbjs.requestBids({ adUnits: [] });

    expect(testWindow.__tsjs_prebid_diagnostics.userIdModules).toEqual({
      includedModules: ['userId', 'sharedIdSystem', 'identityLinkIdSystem'],
      configuredUserIdNames: ['pairId', 'sharedId'],
      missingConfiguredUserIdNames: ['pairId'],
    });
    expect(
      warnSpy.mock.calls.filter(([message]) => String(message).includes('"pairId"'))
    ).toHaveLength(1);
  });

  it('returns the pbjs instance', () => {
    const result = installPrebidNpm();
    expect(result).toBe(mockPbjs);
  });

  it('installs only once per page via the __tsjsPrebidShimInstalled sentinel', () => {
    const first = installPrebidNpm();
    const wrappedRequestBids = mockPbjs.requestBids;
    const second = installPrebidNpm();

    expect(second).toBe(first);
    expect(mockRegisterBidAdapter).toHaveBeenCalledTimes(1);
    expect(mockPbjs.requestBids).toBe(wrappedRequestBids);
    expect(testWindow.__tsjsPrebidShimInstalled).toBe(true);
  });

  it.each([[undefined], [['sharedIdSystem', 42]]])(
    'skips managed IDs with an unverifiable module inventory (%j)',
    (installedModules) => {
      mockPbjs.installedModules = installedModules;
      testWindow.__tcfapi = terminalCmp();
      testWindow.__tsjs_prebid = { managedUserIds: [MANAGED_USER_ID] };
      mockGetConfig.mockImplementation((key?: string) =>
        key === 'userSync.userIds' ? [{ name: 'sharedId' }, { name: 'pairId' }] : {}
      );
      const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => {});

      installPrebidNpm();
      mockPbjs.requestBids({ adUnits: [] });

      expect(mockSetConfig).toHaveBeenCalledExactlyOnceWith({ debug: false });
      expect(testWindow.__tcfapi).not.toHaveBeenCalled();
      expect(testWindow.__tsjs_prebid_diagnostics?.userIdModules).toEqual({
        includedModules: [],
        configuredUserIdNames: ['pairId', 'sharedId'],
        missingConfiguredUserIdNames: [],
      });
      expect(warnSpy.mock.calls.map(([message]) => message)).toEqual([
        '[tsjs-prebid] pbjs.installedModules is unavailable or invalid; skipping managed User IDs',
        '[tsjs-prebid] pbjs.installedModules is unavailable or invalid; cannot verify configured User ID modules',
      ]);
    }
  );

  describe('adapter spec', () => {
    function getAdapterSpec(): TestAdapterSpec {
      installPrebidNpm();
      return mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec;
    }

    it('isBidRequestValid always returns true', () => {
      const spec = getAdapterSpec();
      expect(spec.isBidRequestValid({})).toBe(true);
    });

    it('buildRequests creates a POST request to /auction', () => {
      const spec = getAdapterSpec();
      const bidRequests = [
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ];

      const result = spec.buildRequests(bidRequests);

      expect(result.method).toBe('POST');
      expect(result.url).toBe('/auction');
      expect(result.options).toEqual({ contentType: 'application/json' });

      const payload = JSON.parse(result.data);
      expect(payload.adUnits).toHaveLength(1);
      expect(payload.adUnits[0].code).toBe('div-gpt-1');
      expect(payload.eids).toBeUndefined();
    });

    function bidRequestsFor(bidder: string): Array<Record<string, unknown>> {
      return [
        {
          adUnitCode: 'div-gpt-1',
          bidder,
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ];
    }

    it('buildRequests builds no request while the auction is off', () => {
      testWindow.__tsjs_prebid = { auctionEnabled: false, serverSideBidders: [] };
      const spec = getAdapterSpec();

      // A publisher alias of trustedServer runs this same spec under its own code.
      expect(spec.buildRequests(bidRequestsFor('trustedServer'))).toEqual([]);
      expect(spec.buildRequests(bidRequestsFor('exampleAlias'))).toEqual([]);
      expect(mockGetUserIdsAsEids).not.toHaveBeenCalled();
    });

    it('buildRequests still posts to /auction when auctionEnabled is absent', () => {
      testWindow.__tsjs_prebid = { serverSideBidders: [] };
      const spec = getAdapterSpec();

      const result = spec.buildRequests(bidRequestsFor('exampleAlias'));

      expect(Array.isArray(result)).toBe(false);
      expect(result.method).toBe('POST');
      expect(result.url).toMatch(/\/auction$/);
    });

    describe('auction context', () => {
      beforeEach(clearContextProviders);
      afterEach(clearContextProviders);

      it('sends registered context as config', () => {
        registerContextProvider('example', () => ({ example_segments: ['111', '222'] }));
        const spec = getAdapterSpec();

        const payload = JSON.parse(spec.buildRequests(bidRequestsFor('trustedServer')).data);

        expect(payload.config).toEqual({ example_segments: ['111', '222'] });
      });

      it('reads providers registered after the adapter is installed', () => {
        const spec = getAdapterSpec();
        registerContextProvider('late', () => ({ late_key: 'late-value' }));

        const payload = JSON.parse(spec.buildRequests(bidRequestsFor('trustedServer')).data);

        expect(payload.config).toEqual({ late_key: 'late-value' });
      });

      it('omits config when no provider is registered', () => {
        const spec = getAdapterSpec();

        const payload = JSON.parse(spec.buildRequests(bidRequestsFor('trustedServer')).data);

        expect(payload).not.toHaveProperty('config');
      });

      it('omits config when every provider returns undefined', () => {
        registerContextProvider('empty', () => undefined);
        const spec = getAdapterSpec();

        const payload = JSON.parse(spec.buildRequests(bidRequestsFor('trustedServer')).data);

        expect(payload).not.toHaveProperty('config');
      });

      it('builds the request when a provider throws', () => {
        registerContextProvider('broken', () => {
          throw new Error('provider failure');
        });
        registerContextProvider('working', () => ({ kept_key: true }));
        const spec = getAdapterSpec();

        const result = spec.buildRequests(bidRequestsFor('trustedServer'));

        expect(result.method).toBe('POST');
        const payload = JSON.parse(result.data);
        expect(payload.adUnits[0].code).toBe('div-gpt-1');
        expect(payload.config).toEqual({ kept_key: true });
      });

      it('omits config when the only provider throws', () => {
        registerContextProvider('broken', () => {
          throw new Error('provider failure');
        });
        const spec = getAdapterSpec();

        const result = spec.buildRequests(bidRequestsFor('trustedServer'));

        expect(result.method).toBe('POST');
        expect(JSON.parse(result.data)).not.toHaveProperty('config');
      });

      it('builds no request while the auction is off', () => {
        const provider = vi.fn(() => ({ example_segments: ['111'] }));
        registerContextProvider('example', provider);
        testWindow.__tsjs_prebid = { auctionEnabled: false, serverSideBidders: [] };
        const spec = getAdapterSpec();

        expect(spec.buildRequests(bidRequestsFor('trustedServer'))).toEqual([]);
        expect(provider).not.toHaveBeenCalled();
      });
    });

    it('buildRequests includes current Prebid EIDs in the /auction payload', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        {
          source: 'id5-sync.com',
          uids: [{ id: 'ID5_abc', atype: 1 }],
        },
        {
          source: 'sharedid.org',
          uids: [{ id: 'shared_123' }, { id: 'shared_456', atype: 3 }],
        },
        {
          source: 'google.com',
          uids: [{ id: 'pair_123', atype: 571187 }],
        },
      ]);

      const result = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      const payload = JSON.parse(result.data);
      expect(payload.eids).toEqual([
        {
          source: 'id5-sync.com',
          uids: [{ id: 'ID5_abc', atype: 1 }],
        },
        {
          source: 'sharedid.org',
          uids: [{ id: 'shared_123' }, { id: 'shared_456', atype: 3 }],
        },
        {
          source: 'google.com',
          uids: [{ id: 'pair_123', atype: 571187 }],
        },
      ]);
    });

    it('forwards the opaque LiveRamp envelope as a liveramp.com EID', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        {
          source: 'liveramp.com',
          uids: [{ id: 'opaque-test-envelope', atype: 3 }],
        },
      ]);

      const request = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidId: 'bid-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      expect(JSON.parse(request.data).eids).toEqual([
        {
          source: 'liveramp.com',
          uids: [{ id: 'opaque-test-envelope', atype: 3 }],
        },
      ]);
    });

    it('drops empty and malformed LiveRamp envelope values', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        {
          source: 'liveramp.com',
          uids: [
            { id: '' },
            { id: undefined as unknown as string },
            { id: 'opaque-valid-envelope', atype: 3 },
          ],
        },
        { source: '', uids: [{ id: 'opaque-invalid-source' }] },
      ]);

      const request = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      expect(JSON.parse(request.data).eids).toEqual([
        {
          source: 'liveramp.com',
          uids: [{ id: 'opaque-valid-envelope', atype: 3 }],
        },
      ]);
    });

    it('never writes an opaque LiveRamp envelope to logs', () => {
      const sentinel = 'opaque-envelope-must-not-be-logged';
      const spies = [
        vi.spyOn(log, 'debug').mockImplementation(() => {}),
        vi.spyOn(log, 'info').mockImplementation(() => {}),
        vi.spyOn(log, 'warn').mockImplementation(() => {}),
        vi.spyOn(log, 'error').mockImplementation(() => {}),
      ];
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'liveramp.com', uids: [{ id: sentinel, atype: 3 }] },
      ]);

      spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      const logged = spies.flatMap((spy) => spy.mock.calls).flat();
      expect(logged.some((value) => JSON.stringify(value).includes(sentinel))).toBe(false);
    });

    it('buildRequests appends EIDs configured in ortb2.user.ext.eids after User ID Module EIDs', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);
      configureOrtb2Eids([
        { source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] },
        { source: 'uidapi.com', uids: [{ id: 'uid2_token', atype: 3 }] },
      ]);

      const result = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      expect(JSON.parse(result.data).eids).toEqual([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
        { source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] },
        { source: 'uidapi.com', uids: [{ id: 'uid2_token', atype: 3 }] },
      ]);
    });

    it('buildRequests merges uids for a source present in both the User ID Module and ortb2', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'criteo.com', uids: [{ id: 'criteo_module', atype: 1 }] },
      ]);
      configureOrtb2Eids([
        {
          source: 'criteo.com',
          uids: [
            { id: 'criteo_module', atype: 3 },
            { id: 'criteo_configured', atype: 3 },
          ],
        },
      ]);

      const result = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      expect(JSON.parse(result.data).eids).toEqual([
        {
          source: 'criteo.com',
          uids: [
            { id: 'criteo_module', atype: 1 },
            { id: 'criteo_configured', atype: 3 },
          ],
        },
      ]);
    });

    it('buildRequests collapses an EID repeated within ortb2.user.ext.eids', () => {
      const spec = getAdapterSpec();
      configureOrtb2Eids([
        { source: 'id5-sync.com', uids: [{ id: 'ID5_abc', atype: 1 }] },
        { source: 'id5-sync.com', uids: [{ id: 'ID5_abc', atype: 1 }] },
      ]);

      const result = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      expect(JSON.parse(result.data).eids).toEqual([
        { source: 'id5-sync.com', uids: [{ id: 'ID5_abc', atype: 1 }] },
      ]);
    });

    it.each(['cookie', 'localStorage'])(
      'honors an empty Prebid opt-out in %s throughout the auction',
      (storage) => {
        configureOrtb2Eids([{ source: 'partner.example.com', uids: [{ id: 'configured' }] }]);
        mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
          opts?.bidsBackHandler?.();
        });
        const pbjs = installPrebidNpm();
        const spec = mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec;
        delete (mockPbjs as { getUserIdsAsEids?: unknown }).getUserIdsAsEids;
        try {
          if (storage === 'cookie') document.cookie = '_pbjs_id_optout=; Path=/';
          else localStorage.setItem('_pbjs_id_optout', '');
          document.cookie = 'ts-eids=stale; Path=/';
          expect(JSON.parse(spec.buildRequests([]).data).eids).toBeUndefined();
          expect(document.cookie).not.toMatch(/(?:^|; )ts-eids=/);
          pbjs.requestBids({
            adUnits: [{ bids: [{ bidder: 'example', params: {} }] }],
          } as unknown as RequestBidsArg);
          expect(document.cookie).not.toMatch(/(?:^|; )ts-eids=/);
        } finally {
          document.cookie = '_pbjs_id_optout=; Path=/; Max-Age=0';
          localStorage.removeItem('_pbjs_id_optout');
          mockPbjs.getUserIdsAsEids = mockGetUserIdsAsEids;
        }
      }
    );

    it('builds an ID-free auction when cookie expiry is blocked', () => {
      const spec = getAdapterSpec();
      configureOrtb2Eids([{ source: 'partner.example.com', uids: [{ id: 'configured' }] }]);
      localStorage.setItem('_pbjs_id_optout', '');
      const setter = vi.spyOn(document, 'cookie', 'set').mockImplementation(() => {
        throw new DOMException('Cookie access denied', 'SecurityError');
      });
      try {
        expect(JSON.parse(spec.buildRequests([]).data).eids).toBeUndefined();
        expect(setter).toHaveBeenCalled();
      } finally {
        setter.mockRestore();
        localStorage.removeItem('_pbjs_id_optout');
      }
    });

    it('buildRequests includes ortb2 EIDs when the User ID Module is not installed', () => {
      const spec = getAdapterSpec();
      configureOrtb2Eids([{ source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] }]);
      delete (mockPbjs as { getUserIdsAsEids?: unknown }).getUserIdsAsEids;

      try {
        const result = spec.buildRequests([
          {
            adUnitCode: 'div-gpt-1',
            bidder: 'trustedServer',
            mediaTypes: { banner: { sizes: [[300, 250]] } },
            params: {},
          },
        ]);

        expect(JSON.parse(result.data).eids).toEqual([
          { source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] },
        ]);
      } finally {
        mockPbjs.getUserIdsAsEids = mockGetUserIdsAsEids;
      }
    });

    it('buildRequests ignores malformed ortb2.user.ext.eids entries', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);
      configureOrtb2Eids([
        null,
        'not-an-eid',
        { source: '', uids: [{ id: 'no-source' }] },
        { source: 'empty-uids.example', uids: [] },
        { source: 'bad-uid.example', uids: [{ id: 42 }] },
        { source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] },
      ]);

      const result = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      expect(JSON.parse(result.data).eids).toEqual([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
        { source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] },
      ]);
    });

    it('buildRequests keeps User ID Module EIDs when reading the ortb2 config throws', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);
      mockGetConfig.mockImplementation((key?: string) => {
        if (key === 'ortb2') {
          throw new Error('config unavailable');
        }
        return undefined;
      });

      const result = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      expect(JSON.parse(result.data).eids).toEqual([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);
    });

    // RTD providers merge EIDs into the auction's `ortb2Fragments.global`, which
    // adapters receive as `bidderRequest.ortb2`; `getConfig('ortb2')` never has them.
    function bidderRequestWithEids(user: Record<string, unknown>): Record<string, unknown> {
      return { bidderCode: 'trustedServer', ortb2: { user } };
    }

    const trustedServerBids = [
      {
        adUnitCode: 'div-gpt-1',
        bidder: 'trustedServer',
        mediaTypes: { banner: { sizes: [[300, 250]] } },
        params: {},
      },
    ];

    it('buildRequests sends auction FPD EIDs in forwardOnlyEids, not eids', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);

      const result = spec.buildRequests(
        trustedServerBids,
        bidderRequestWithEids({
          ext: { eids: [{ source: 'uidapi.com', uids: [{ id: 'rtd_token', atype: 3 }] }] },
          eids: [{ source: 'rtd.example.com', uids: [{ id: 'rtd_uid', atype: 1, ext: { x: 1 } }] }],
        })
      );

      const payload = JSON.parse(result.data);
      expect(payload.eids).toEqual([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);
      expect(payload.forwardOnlyEids).toEqual([
        { source: 'uidapi.com', uids: [{ id: 'rtd_token', atype: 3 }] },
        { source: 'rtd.example.com', uids: [{ id: 'rtd_uid', atype: 1, ext: { x: 1 } }] },
      ]);
    });

    it('buildRequests does not repeat a uid already in eids in forwardOnlyEids', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);
      configureOrtb2Eids([{ source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] }]);

      // Prebid copies User ID Module and configured EIDs into the auction FPD too.
      const result = spec.buildRequests(
        trustedServerBids,
        bidderRequestWithEids({
          ext: {
            eids: [
              { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
              {
                source: 'liveramp.com',
                uids: [
                  { id: 'envelope_abc', atype: 3 },
                  { id: 'envelope_rtd', atype: 3 },
                ],
              },
              { source: 'uidapi.com', uids: [{ id: 'rtd_token' }, { id: 'rtd_token' }] },
            ],
          },
          eids: [{ source: 'uidapi.com', uids: [{ id: 'rtd_token', atype: 3 }] }],
        })
      );

      const payload = JSON.parse(result.data);
      expect(payload.eids).toEqual([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
        { source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] },
      ]);
      expect(payload.forwardOnlyEids).toEqual([
        { source: 'liveramp.com', uids: [{ id: 'envelope_rtd', atype: 3 }] },
        { source: 'uidapi.com', uids: [{ id: 'rtd_token' }] },
      ]);
    });

    it('buildRequests omits forwardOnlyEids when the auction FPD adds nothing new', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);

      const result = spec.buildRequests(
        trustedServerBids,
        bidderRequestWithEids({
          ext: { eids: [{ source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] }] },
        })
      );

      expect(JSON.parse(result.data)).not.toHaveProperty('forwardOnlyEids');
    });

    it.each([
      ['absent', undefined],
      ['null', null],
      ['a string', 'not-a-bidder-request'],
      ['without ortb2', { bidderCode: 'trustedServer' }],
      ['with malformed ortb2', { ortb2: 'not-ortb2' }],
      ['with malformed user EIDs', { ortb2: { user: { eids: 'x', ext: { eids: [null, 42] } } } }],
      [
        'with a throwing ortb2 getter',
        Object.defineProperty({}, 'ortb2', {
          get() {
            throw new Error('unreadable');
          },
        }),
      ],
    ])('buildRequests keeps User ID Module EIDs when bidderRequest is %s', (_, bidderRequest) => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);

      const result = spec.buildRequests(
        trustedServerBids,
        bidderRequest as Record<string, unknown> | undefined
      );

      const payload = JSON.parse(result.data);
      expect(payload.eids).toEqual([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);
      expect(payload).not.toHaveProperty('forwardOnlyEids');
      expect(payload.adUnits).toHaveLength(1);
    });

    it('buildRequests sends forwardOnlyEids when the User ID Module is not installed', () => {
      const spec = getAdapterSpec();
      delete (mockPbjs as { getUserIdsAsEids?: unknown }).getUserIdsAsEids;

      try {
        const result = spec.buildRequests(
          trustedServerBids,
          bidderRequestWithEids({
            ext: { eids: [{ source: 'uidapi.com', uids: [{ id: 'rtd_token', atype: 3 }] }] },
          })
        );

        const payload = JSON.parse(result.data);
        expect(payload.eids).toBeUndefined();
        expect(payload.forwardOnlyEids).toEqual([
          { source: 'uidapi.com', uids: [{ id: 'rtd_token', atype: 3 }] },
        ]);
      } finally {
        mockPbjs.getUserIdsAsEids = mockGetUserIdsAsEids;
      }
    });

    it.each(['cookie', 'localStorage'])(
      'buildRequests clears eids and forwardOnlyEids under a Prebid opt-out in %s',
      (storage) => {
        const spec = getAdapterSpec();
        mockGetUserIdsAsEids.mockReturnValue([
          { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
        ]);
        try {
          if (storage === 'cookie') document.cookie = '_pbjs_id_optout=1; Path=/';
          else localStorage.setItem('_pbjs_id_optout', '1');

          const result = spec.buildRequests(
            trustedServerBids,
            bidderRequestWithEids({
              ext: { eids: [{ source: 'uidapi.com', uids: [{ id: 'rtd_token', atype: 3 }] }] },
            })
          );

          const payload = JSON.parse(result.data);
          expect(payload).not.toHaveProperty('eids');
          expect(payload).not.toHaveProperty('forwardOnlyEids');
        } finally {
          document.cookie = '_pbjs_id_optout=; Path=/; Max-Age=0';
          localStorage.removeItem('_pbjs_id_optout');
        }
      }
    );

    it('buildRequests sends nothing, including auction FPD EIDs, while the auction is off', () => {
      testWindow.__tsjs_prebid = { auctionEnabled: false, serverSideBidders: [] };
      const spec = getAdapterSpec();
      const bidderRequest = bidderRequestWithEids({
        ext: { eids: [{ source: 'uidapi.com', uids: [{ id: 'rtd_token', atype: 3 }] }] },
      });

      expect(spec.buildRequests(trustedServerBids, bidderRequest)).toEqual([]);
      expect(mockGetUserIdsAsEids).not.toHaveBeenCalled();
    });

    it('buildRequests clears stale ts-eids cookie when current Prebid EIDs are absent', () => {
      const spec = getAdapterSpec();
      document.cookie = 'ts-eids=stale-value';
      mockGetUserIdsAsEids.mockReturnValue([]);

      spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      expect(document.cookie).toBe('');
    });

    it('buildRequests preserves uid ext and sanitizes invalid atype values', () => {
      const spec = getAdapterSpec();
      mockGetUserIdsAsEids.mockReturnValue([
        {
          source: 'adserver.org',
          uids: [
            {
              id: 'uid-with-ext',
              atype: 1,
              ext: { provider: 'liveintent.com', rtiPartner: 'TDID' },
            },
            {
              id: 'uid-bad-atype',
              atype: 2_147_483_648,
              ext: { keep: true },
            },
            {
              id: 'uid-float-atype',
              atype: 1.5,
            },
          ],
        },
      ]);

      const result = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          params: {},
        },
      ]);

      const payload = JSON.parse(result.data);
      expect(payload.eids).toEqual([
        {
          source: 'adserver.org',
          uids: [
            {
              id: 'uid-with-ext',
              atype: 1,
              ext: { provider: 'liveintent.com', rtiPartner: 'TDID' },
            },
            {
              id: 'uid-bad-atype',
              ext: { keep: true },
            },
            {
              id: 'uid-float-atype',
            },
          ],
        },
      ]);
    });

    it('buildRequests uses custom endpoint when configured', () => {
      mockRegisterBidAdapter.mockClear();
      installPrebidNpm({ endpoint: '/custom/auction' });
      const spec = mockRegisterBidAdapter.mock.calls[0][2];

      const result = spec.buildRequests([
        {
          adUnitCode: 'slot1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
        },
      ]);

      expect(result.url).toBe('/custom/auction');
    });

    describe('price floors', () => {
      function floorBid(overrides: Record<string, unknown> = {}): Record<string, unknown> {
        return {
          adUnitCode: 'div-gpt-floor',
          bidId: 'bid-floor',
          bidder: 'trustedServer',
          mediaTypes: {
            banner: {
              sizes: [
                [300, 250],
                [728, 90],
              ],
            },
          },
          params: {},
          ...overrides,
        };
      }

      function builtUnits(bids: Array<Record<string, unknown>>): Array<Record<string, unknown>> {
        const spec = getAdapterSpec();
        return JSON.parse(spec.buildRequests(bids).data as unknown as string).adUnits;
      }

      it('sends the priceFloors wildcard floor in USD when no banner size parses', () => {
        const getFloor = vi.fn(() => ({ currency: 'USD', floor: 1.25 }));

        const [unit] = builtUnits([floorBid({ getFloor, mediaTypes: { banner: {} } })]);

        expect(unit).toMatchObject({ bidfloor: 1.25, bidfloorcur: 'USD' });
        expect(getFloor).toHaveBeenCalledTimes(1);
        expect(getFloor).toHaveBeenCalledWith({ currency: 'USD', mediaType: 'banner', size: '*' });
      });

      it('sends the lowest per-size floor when every size has one', () => {
        const getFloor = vi.fn(({ size }: { size: unknown }) => {
          const [width] = size as number[];
          return { currency: 'USD', floor: width === 300 ? 0.8 : 0.5 };
        });

        const [unit] = builtUnits([floorBid({ getFloor })]);

        expect(unit).toMatchObject({ bidfloor: 0.5, bidfloorcur: 'USD' });
        expect(getFloor.mock.calls.map(([params]) => params.size)).toEqual([
          [300, 250],
          [728, 90],
        ]);
      });

      it('ignores a wildcard default above every per-size floor', () => {
        // priceFloors stores `default` as the all-`*` rule, so a wildcard
        // query returns it even though each size has a lower rule.
        const getFloor = vi.fn(({ size }: { size: unknown }) => {
          if (size === '*') return { currency: 'USD', floor: 1.0 };
          const [width] = size as number[];
          return { currency: 'USD', floor: width === 300 ? 0.5 : 0.8 };
        });

        const [unit] = builtUnits([floorBid({ getFloor })]);

        expect(unit).toMatchObject({ bidfloor: 0.5, bidfloorcur: 'USD' });
        expect(getFloor).not.toHaveBeenCalledWith(expect.objectContaining({ size: '*' }));
      });

      it.each([
        ['no rule', {}],
        ['a null result', null],
        ['a non-USD currency', { currency: 'EUR', floor: 0.3 }],
        ['a NaN floor', { currency: 'USD', floor: Number.NaN }],
      ])('sends no floor when one size has %s', (_label, unfloored) => {
        const getFloor = vi.fn(({ size }: { size: unknown }) => {
          const [width] = size as number[];
          return width === 300 ? { currency: 'USD', floor: 0.8 } : unfloored;
        });

        const [unit] = builtUnits([floorBid({ getFloor })]);

        expect(getFloor).toHaveBeenCalledTimes(2);
        expect(unit).not.toHaveProperty('bidfloor');
        expect(unit).not.toHaveProperty('bidfloorcur');
      });

      it.each([
        ['a non-USD currency', { currency: 'EUR', floor: 1 }],
        ['a NaN floor', { currency: 'USD', floor: Number.NaN }],
        ['a negative floor', { currency: 'USD', floor: -1 }],
        ['an infinite floor', { currency: 'USD', floor: Number.POSITIVE_INFINITY }],
      ])('sends no floor for %s', (_label, result) => {
        const [unit] = builtUnits([floorBid({ getFloor: () => result })]);

        expect(unit).not.toHaveProperty('bidfloor');
        expect(unit).not.toHaveProperty('bidfloorcur');
      });

      it('sends no floor and still builds the request when getFloor throws', () => {
        const debugSpy = vi.spyOn(log, 'debug').mockImplementation(() => {});
        const getFloor = () => {
          throw new Error('floor lookup failed');
        };

        const [unit] = builtUnits([floorBid({ getFloor, ortb2Imp: { bidfloor: 2 } })]);

        expect(unit.code).toBe('div-gpt-floor');
        expect(unit).not.toHaveProperty('bidfloor');
        expect(debugSpy).toHaveBeenCalledWith(
          '[tsjs-prebid] getFloor failed; sending no floor',
          expect.any(Error)
        );
      });

      it.each([
        ['no currency', { bidfloor: 0.3 }, 0.3],
        ['USD', { bidfloor: 0.4, bidfloorcur: 'USD' }, 0.4],
        ['a non-USD currency', { bidfloor: 0.4, bidfloorcur: 'EUR' }, undefined],
      ])(
        'falls back to ortb2Imp.bidfloor with %s when getFloor is missing',
        (_label, ortb2Imp, expected) => {
          const [unit] = builtUnits([floorBid({ ortb2Imp })]);

          if (expected === undefined) {
            expect(unit).not.toHaveProperty('bidfloor');
          } else {
            expect(unit).toMatchObject({ bidfloor: expected, bidfloorcur: 'USD' });
          }
        }
      );

      it('sends no floor field when neither getFloor nor ortb2Imp.bidfloor exists', () => {
        const [unit] = builtUnits([floorBid()]);

        expect(unit).not.toHaveProperty('bidfloor');
        expect(unit).not.toHaveProperty('bidfloorcur');
      });

      it('uses the first trustedServer bid floor for a repeated ad unit code', () => {
        const units = builtUnits([
          floorBid({ getFloor: () => ({ currency: 'USD', floor: 0.7 }) }),
          floorBid({ bidId: 'bid-floor-2', getFloor: () => ({ currency: 'USD', floor: 0.2 }) }),
        ]);

        expect(units).toHaveLength(1);
        expect(units[0]).toMatchObject({ bidfloor: 0.7, bidfloorcur: 'USD' });
      });
    });

    it('interpretResponse parses seatbid and returns Prebid bids', () => {
      const spec = getAdapterSpec();

      const built = spec.buildRequests([
        {
          adUnitCode: 'div-gpt-1',
          bidId: 'bid-1',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
        },
      ]);

      const serverResponse = {
        body: {
          seatbid: [
            {
              seat: 'appnexus',
              bid: [
                {
                  impid: 'div-gpt-1',
                  price: 4.5,
                  adm: '<div>Creative</div>',
                  w: 300,
                  h: 250,
                  crid: 'cr-789',
                  adomain: ['advertiser.com'],
                },
              ],
            },
          ],
        },
      };

      const bids = spec.interpretResponse(serverResponse, built);

      expect(bids).toHaveLength(1);
      expect(bids[0]).toEqual(
        expect.objectContaining({
          requestId: 'bid-1',
          cpm: 4.5,
          width: 300,
          height: 250,
          ad: '<div>Creative</div>',
          currency: 'USD',
          netRevenue: true,
          bidderCode: 'appnexus',
        })
      );
    });

    it('interpretResponse handles empty/missing seatbid', () => {
      const spec = getAdapterSpec();
      const built = spec.buildRequests([]);

      expect(spec.interpretResponse({ body: {} }, built)).toEqual([]);
      expect(spec.interpretResponse({ body: null }, built)).toEqual([]);
      expect(spec.interpretResponse({}, built)).toEqual([]);
    });

    it('keeps request mapping isolated across overlapping auctions', () => {
      const spec = getAdapterSpec();

      const requestA = spec.buildRequests([
        {
          adUnitCode: 'slot-a',
          bidId: 'bid-a',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
        },
      ]);
      const requestB = spec.buildRequests([
        {
          adUnitCode: 'slot-b',
          bidId: 'bid-b',
          bidder: 'trustedServer',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
        },
      ]);

      const responseA = {
        body: {
          seatbid: [
            {
              seat: 'appnexus',
              bid: [{ impid: 'slot-a', price: 1.1, adm: '<div>A</div>', w: 300, h: 250 }],
            },
          ],
        },
      };
      const responseB = {
        body: {
          seatbid: [
            {
              seat: 'rubicon',
              bid: [{ impid: 'slot-b', price: 2.2, adm: '<div>B</div>', w: 300, h: 250 }],
            },
          ],
        },
      };

      const bidsA = spec.interpretResponse(responseA, requestA);
      const bidsB = spec.interpretResponse(responseB, requestB);

      expect(bidsA[0].requestId).toBe('bid-a');
      expect(bidsB[0].requestId).toBe('bid-b');
    });
  });

  describe('GPP US refusal', () => {
    const gppWindow = window as GppWindow;
    const syntheticEid = {
      source: 'sharedid.org',
      uids: [{ id: 'synthetic-shared-id', atype: 1 }],
    };
    const bidRequest = {
      adUnitCode: 'div-gpt-1',
      bidder: 'trustedServer',
      mediaTypes: { banner: { sizes: [[300, 250]] } },
      params: {},
    };
    const refused = {
      usnat: usnat({ SaleOptOut: 1, SharingOptOut: 1, TargetedAdvertisingOptOut: 1 }),
    };
    const gppReading = (
      parsedSections: Record<string, unknown>,
      applicableSections = [7],
      gppString = 'synthetic-gpp'
    ) => ({ ...ready(gppString, applicableSections), parsedSections });

    function hasEidsCookie(): boolean {
      return document.cookie.split('; ').some((part) => part.startsWith('ts-eids='));
    }

    function install(): { pbjs: ReturnType<typeof installPrebidNpm>; spec: TestAdapterSpec } {
      const pbjs = installPrebidNpm();
      return { pbjs, spec: mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec };
    }

    function build(spec: TestAdapterSpec) {
      const request = spec.buildRequests([bidRequest]);
      return { request, payload: JSON.parse(request.data as unknown as string) };
    }

    beforeEach(() => {
      delete gppWindow.__gpp;
      mockGetUserIdsAsEids.mockReturnValue([syntheticEid]);
    });

    afterEach(() => {
      delete gppWindow.__gpp;
      document.cookie = 'ts-eids=; Path=/; Max-Age=0';
    });

    it('runs the auction without EIDs and drops ts-eids after an applicable refusal', () => {
      document.cookie = 'ts-eids=synthetic-stale; Path=/';
      gppWindow.__gpp = cmp(gppReading(refused)).api;
      const { spec } = install();

      const { request, payload } = build(spec);

      expect(request.method).toBe('POST');
      expect(request.url).toBe('/auction');
      expect(payload.adUnits.map((unit: { code: string }) => unit.code)).toEqual(['div-gpt-1']);
      expect(payload).not.toHaveProperty('eids');
      expect(hasEidsCookie()).toBe(false);
    });

    it('withholds auction FPD EIDs in forwardOnlyEids after an applicable refusal', () => {
      const rtdEid = { source: 'uidapi.com', uids: [{ id: 'synthetic-rtd-token', atype: 3 }] };
      const vendor = cmp(gppReading({ usnat: usnat() }));
      gppWindow.__gpp = vendor.api;
      const { spec } = install();
      const buildPayload = () =>
        JSON.parse(
          spec.buildRequests([bidRequest], { ortb2: { user: { ext: { eids: [rtdEid] } } } })
            .data as unknown as string
        );
      expect(buildPayload().forwardOnlyEids).toEqual([rtdEid]);

      vendor.change(gppReading(refused, [7], 'synthetic-gpp-refused'));

      expect(buildPayload()).not.toHaveProperty('forwardOnlyEids');
    });

    it('sends EIDs when the applicable section has no refusal', () => {
      gppWindow.__gpp = cmp(gppReading({ usnat: usnat() })).api;
      const { spec } = install();

      expect(build(spec).payload.eids).toEqual([syntheticEid]);
    });

    it('follows a refusal saved on the page before the next auction', () => {
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      const vendor = cmp(gppReading({ usnat: usnat() }));
      gppWindow.__gpp = vendor.api;
      const { pbjs, spec } = install();
      expect(build(spec).payload.eids).toEqual([syntheticEid]);
      pbjs.requestBids({ adUnits: [] } as unknown as RequestBidsArg);
      expect(hasEidsCookie()).toBe(true);

      vendor.change(gppReading(refused, [7], 'synthetic-gpp-refused'));
      expect(hasEidsCookie(), 'the refusal withdraws ts-eids before any auction').toBe(false);

      expect(build(spec).payload).not.toHaveProperty('eids');
      pbjs.requestBids({ adUnits: [] } as unknown as RequestBidsArg);
      expect(hasEidsCookie(), 'bidsBackHandler does not rewrite ts-eids').toBe(false);
    });

    it('sends EIDs and rewrites ts-eids after a later reading without a refusal', () => {
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      const vendor = cmp(gppReading(refused));
      gppWindow.__gpp = vendor.api;
      const { pbjs, spec } = install();
      expect(build(spec).payload).not.toHaveProperty('eids');

      vendor.change(gppReading({ usnat: usnat() }, [7], 'synthetic-gpp-allowed'));

      expect(build(spec).payload.eids).toEqual([syntheticEid]);
      pbjs.requestBids({ adUnits: [] } as unknown as RequestBidsArg);
      expect(hasEidsCookie()).toBe(true);
    });

    it('keeps a ready refusal while the CMP edits its parsed sections', () => {
      const parsedSections = { usnat: usnat({ SaleOptOut: 1 }) };
      const vendor = cmp({ ...ready('synthetic-gpp'), parsedSections });
      gppWindow.__gpp = vendor.api;
      const { spec } = install();
      expect(build(spec).payload).not.toHaveProperty('eids');

      // A draft in the CMP UI reuses the handed-over object before it is ready.
      (parsedSections.usnat[0] as Record<string, unknown>).SaleOptOut = 2;
      vendor.change({ ...ready('synthetic-gpp'), signalStatus: 'not ready', parsedSections });

      expect(build(spec).payload).not.toHaveProperty('eids');
    });

    it('installs and builds when a third-party __gpp accessor throws from the start', () => {
      Object.defineProperty(gppWindow, '__gpp', {
        configurable: true,
        get() {
          throw new Error('synthetic unreadable accessor');
        },
      });

      const { spec } = install();

      expect(spec).toBeDefined();
      expect(build(spec).payload.eids).toEqual([syntheticEid]);
    });

    it('keeps the last reading when a third-party __gpp accessor throws', () => {
      gppWindow.__gpp = cmp(gppReading(refused)).api;
      const { spec } = install();
      Object.defineProperty(gppWindow, '__gpp', {
        configurable: true,
        get() {
          throw new Error('synthetic unreadable accessor');
        },
      });

      const { request, payload } = build(spec);

      expect(request.url).toBe('/auction');
      expect(payload).not.toHaveProperty('eids');
    });

    it('decides a synchronous first refusal before the CMP edits its parsed sections', () => {
      document.cookie = 'ts-eids=synthetic-stale; Path=/';
      const parsedSections = { usnat: usnat({ SaleOptOut: 1 }) };
      const vendor = cmp({ ...ready('synthetic-gpp'), parsedSections });
      gppWindow.__gpp = ((command, callback, parameter) => {
        const result = vendor.api(command, callback, parameter);
        // The CMP reuses the handed-over object for a draft once ping returns.
        if (command === 'ping') (parsedSections.usnat[0] as Record<string, unknown>).SaleOptOut = 2;
        return result;
      }) as GppApi;
      const { spec } = install();

      expect(build(spec).payload).not.toHaveProperty('eids');
      expect(hasEidsCookie()).toBe(false);
    });

    it('refuses through an applicable state section', () => {
      gppWindow.__gpp = cmp(gppReading({ usca: { SaleOptOut: 2, SharingOptOut: 1 } }, [8])).api;
      const { spec } = install();

      expect(build(spec).payload).not.toHaveProperty('eids');
    });

    it.each([
      ['a refusal in a section that does not apply', () => cmp(gppReading(refused, [8])).api],
      ['[-1]', () => cmp(gppReading(refused, [-1])).api],
      ['a CMP without parsed sections', () => cmp(ready('synthetic-gpp', [7])).api],
      [
        'a CMP that is not ready',
        () => cmp({ ...gppReading(refused), signalStatus: 'not ready' }).api,
      ],
      ['no GPP API', () => undefined],
    ])('keeps sending EIDs with %s', (_name, api) => {
      const value = api();
      if (value) gppWindow.__gpp = value;
      const { spec } = install();

      expect(build(spec).payload.eids).toEqual([syntheticEid]);
    });
  });

  describe('requestBids shim', () => {
    beforeEach(() => {
      testWindow.__tsjs_prebid = {
        serverSideBidders: ['appnexus', 'rubicon', 'kargo', 'openx'],
      };
    });

    it('limits a global request to opts.adUnitCodes', () => {
      const selected = document.createElement('div');
      selected.id = 'selected-global-unit';
      const unselected = document.createElement('div');
      unselected.id = 'unselected-global-unit';
      document.body.append(selected, unselected);
      const selectedUnit = {
        code: selected.id,
        bids: [{ bidder: 'appnexus', params: { placementId: 1 } }],
      };
      const unselectedUnit = {
        code: unselected.id,
        bids: [{ bidder: 'rubicon', params: { accountId: 2 } }],
      };
      mockPbjs.adUnits = [selectedUnit, unselectedUnit];
      const pbjs = installPrebidNpm();

      pbjs.requestBids({ adUnitCodes: [selected.id] } as unknown as RequestBidsArg);

      expect(selectedUnit.bids.map((bid) => bid.bidder)).toEqual(['trustedServer']);
      expect(unselectedUnit.bids).toEqual([{ bidder: 'rubicon', params: { accountId: 2 } }]);
      expect((testWindow.tsjs as TsjsApi).firstImpression?.slots[selected.id]).toBeDefined();
      expect((testWindow.tsjs as TsjsApi).firstImpression?.slots[unselected.id]).toBeUndefined();

      selected.remove();
      unselected.remove();
    });

    it('limits a global request to a single adUnitCodes string, as Prebid does', () => {
      const selectedUnit: TestAdUnit = {
        code: 'div-selected',
        bids: [{ bidder: 'appnexus', params: { placementId: 1 } }],
      };
      const otherUnit: TestAdUnit = {
        code: 'div-other',
        bids: [{ bidder: 'rubicon', params: { accountId: 2 } }],
      };
      mockPbjs.adUnits = [selectedUnit, otherUnit];
      const pbjs = installPrebidNpm();

      pbjs.requestBids({ adUnitCodes: 'div-selected' } as unknown as RequestBidsArg);

      expect(selectedUnit.bids?.map((bid) => bid.bidder)).toEqual(['trustedServer']);
      expect(otherUnit.bids).toEqual([{ bidder: 'rubicon', params: { accountId: 2 } }]);
    });

    it('limits explicit adUnits to opts.adUnitCodes, as Prebid does', () => {
      const selectedUnit: TestAdUnit = {
        code: 'div-selected',
        bids: [{ bidder: 'appnexus', params: { placementId: 1 } }],
      };
      const otherUnit: TestAdUnit = {
        code: 'div-other',
        bids: [{ bidder: 'rubicon', params: { accountId: 2 } }],
      };
      const pbjs = installPrebidNpm();

      pbjs.requestBids({
        adUnits: [selectedUnit, otherUnit],
        adUnitCodes: ['div-selected'],
      } as unknown as RequestBidsArg);

      expect(selectedUnit.bids?.map((bid) => bid.bidder)).toEqual(['trustedServer']);
      expect(otherUnit.bids).toEqual([{ bidder: 'rubicon', params: { accountId: 2 } }]);
    });

    it('adds no trustedServer bid when the auction is off', () => {
      testWindow.__tsjs_prebid = { auctionEnabled: false, serverSideBidders: [] };
      const pbjs = installPrebidNpm();
      const unit = {
        code: 'div-auction-off',
        bids: [{ bidder: 'exampleBidder', params: { placementId: 1 } }],
      };

      pbjs.requestBids({ adUnits: [unit] } as unknown as RequestBidsArg);

      expect(unit.bids).toEqual([{ bidder: 'exampleBidder', params: { placementId: 1 } }]);
      expect(mockRequestBids).toHaveBeenCalled();
    });

    it('drops a publisher-configured trustedServer bid when the auction is off', () => {
      testWindow.__tsjs_prebid = { auctionEnabled: false, serverSideBidders: [] };
      const pbjs = installPrebidNpm();
      const unit = {
        code: 'div-auction-off',
        bids: [
          { bidder: 'trustedServer', params: {} },
          { bidder: 'exampleBidder', params: {} },
        ],
      };

      pbjs.requestBids({ adUnits: [unit] } as unknown as RequestBidsArg);

      expect(unit.bids).toEqual([{ bidder: 'exampleBidder', params: {} }]);
    });

    it('leaves an empty bid list when the only bid was trustedServer and the auction is off', () => {
      testWindow.__tsjs_prebid = { auctionEnabled: false, serverSideBidders: [] };
      const pbjs = installPrebidNpm();
      const unit = {
        code: 'div-auction-off',
        bids: [{ bidder: 'trustedServer', params: {} }],
      };

      expect(() =>
        pbjs.requestBids({ adUnits: [unit] } as unknown as RequestBidsArg)
      ).not.toThrow();

      expect(unit.bids).toEqual([]);
      expect(mockRequestBids).toHaveBeenCalled();
    });

    it.each([
      { serverSideBidders: ['appnexus'] },
      { auctionEnabled: true, serverSideBidders: ['appnexus'] },
    ])('keeps adding the trustedServer bid when auctionEnabled is absent or true: %j', (config) => {
      testWindow.__tsjs_prebid = config;
      const pbjs = installPrebidNpm();
      const unit = {
        code: 'div-auction-on',
        bids: [{ bidder: 'appnexus', params: { placementId: 1 } }],
      };

      pbjs.requestBids({ adUnits: [unit] } as unknown as RequestBidsArg);

      expect(unit.bids.map((bid) => bid.bidder)).toEqual(['trustedServer']);
    });

    describe('treats an empty adUnitCodes list as every global ad unit', () => {
      it('with the auction on', () => {
        testWindow.__tsjs_prebid = { serverSideBidders: ['appnexus'] };
        const globalUnit: TestAdUnit = {
          code: 'div-global',
          bids: [{ bidder: 'appnexus', params: { placementId: 1 } }],
        };
        mockPbjs.adUnits = [globalUnit];
        const pbjs = installPrebidNpm();

        pbjs.requestBids({ adUnitCodes: [] } as unknown as RequestBidsArg);

        expect(globalUnit.bids?.map((bid) => bid.bidder)).toEqual(['trustedServer']);
      });

      it('with the auction off', () => {
        testWindow.__tsjs_prebid = { auctionEnabled: false, serverSideBidders: [] };
        const globalUnit: TestAdUnit = {
          code: 'div-global',
          bids: [
            { bidder: 'trustedServer', params: {} },
            { bidder: 'exampleBidder', params: {} },
          ],
        };
        mockPbjs.adUnits = [globalUnit];
        const pbjs = installPrebidNpm();

        pbjs.requestBids({ adUnitCodes: [] } as unknown as RequestBidsArg);

        expect(globalUnit.bids).toEqual([{ bidder: 'exampleBidder', params: {} }]);
      });
    });

    it('drops the trustedServer bid from adUnitCodes-selected global units when the auction is off', () => {
      testWindow.__tsjs_prebid = { auctionEnabled: false, serverSideBidders: [] };
      const selectedUnit: TestAdUnit = {
        code: 'div-selected',
        bids: [{ bidder: 'trustedServer', params: {} }],
      };
      const otherUnit: TestAdUnit = {
        code: 'div-other',
        bids: [{ bidder: 'trustedServer', params: {} }],
      };
      mockPbjs.adUnits = [selectedUnit, otherUnit];
      const pbjs = installPrebidNpm();

      pbjs.requestBids({ adUnitCodes: ['div-selected'] } as unknown as RequestBidsArg);

      expect(selectedUnit.bids).toEqual([]);
      expect(otherUnit.bids).toEqual([{ bidder: 'trustedServer', params: {} }]);
    });

    it('preserves publisher ts adserverTargeting while adding trustedServer settings', () => {
      const publisherTargeting = [{ key: 'ts', val: () => 'publisher-value' }];
      mockPbjs.bidderSettings = {
        exampleBidder: { adserverTargeting: publisherTargeting },
      };
      const pbjs = installPrebidNpm();

      pbjs.requestBids({
        adUnits: [{ bids: [{ bidder: 'exampleBidder', params: {} }] }],
      } as unknown as RequestBidsArg);

      const bidderSettings = mockPbjs.bidderSettings as {
        exampleBidder: { adserverTargeting: typeof publisherTargeting };
        trustedServer: {
          allowAlternateBidderCodes: boolean;
          allowedAlternateBidderCodes: string[];
        };
      };
      expect(bidderSettings.exampleBidder.adserverTargeting).toBe(publisherTargeting);
      expect(bidderSettings.exampleBidder.adserverTargeting[0].key).toBe('ts');
      expect(bidderSettings.exampleBidder.adserverTargeting[0].val()).toBe('publisher-value');
      expect(bidderSettings.trustedServer).toEqual(
        expect.objectContaining({
          allowAlternateBidderCodes: true,
          allowedAlternateBidderCodes: ['*'],
        })
      );
    });

    it.each([
      {},
      { storedRequest: true },
      { storedRequest: false },
      { storedRequest: null },
      { storedRequest: 'false' },
      { storedRequest: 0 },
      { storedRequest: [] },
      { storedRequest: { invalid: true } },
    ])('preserves authored stored intent through repeated JSON requests: %j', (intent) => {
      const pbjs = installPrebidNpm();
      const unit = {
        code: 'example-authored',
        bids: [{ bidder: 'trustedServer', params: { bidderParams: {}, ...intent } }],
      };
      const spec = mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec;
      for (let call = 0; call < 2; call++) {
        pbjs.requestBids({ adUnits: [unit] } as unknown as RequestBidsArg);
        const wire = JSON.parse(
          spec.buildRequests([
            {
              adUnitCode: unit.code,
              mediaTypes: { banner: { sizes: [[300, 250]] } },
              ...unit.bids[0],
            },
          ]).data
        );
        expect(wire.adUnits[0].bids[0].params).toEqual({ bidderParams: {}, ...intent });
      }
    });

    it('omits explicitly undefined stored intent from repeated JSON requests', () => {
      const pbjs = installPrebidNpm();
      const unit = {
        code: 'example-undefined-intent',
        bids: [
          {
            bidder: 'trustedServer',
            params: { bidderParams: {}, storedRequest: undefined },
          },
        ],
      };
      const spec = mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec;
      for (let call = 0; call < 2; call++) {
        pbjs.requestBids({ adUnits: [unit] } as unknown as RequestBidsArg);
        const wire = JSON.parse(
          spec.buildRequests([
            {
              adUnitCode: unit.code,
              mediaTypes: { banner: { sizes: [[300, 250]] } },
              ...unit.bids[0],
            },
          ]).data
        );
        const params = wire.adUnits[0].bids[0].params;
        expect(params).toEqual({ bidderParams: {} });
        expect(params).not.toHaveProperty('storedRequest');
      }
    });

    it('serializes disabled stored demand on generated envelopes including inline candidates', () => {
      const pbjs = installPrebidNpm();
      const adUnits = [
        { code: 'empty', bids: [] },
        { code: 'inline', bids: [{ bidder: 'appnexus', params: { placementId: 1 } }] },
      ];
      for (let call = 0; call < 2; call++) {
        pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);
        const payload = JSON.parse(
          (mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec).buildRequests(
            adUnits.map((unit) => ({
              adUnitCode: unit.code,
              mediaTypes: { banner: { sizes: [[300, 250]] } },
              ...unit.bids.find((bid: TestBid) => bid.bidder === 'trustedServer'),
            }))
          ).data
        );
        expect(
          payload.adUnits.map((unit: { bids: TestBid[] }) => unit.bids[0].params?.storedRequest)
        ).toEqual([false, false]);
      }
    });

    it('injects trustedServer bidder into every ad unit', () => {
      const pbjs = installPrebidNpm();

      const adUnits = [
        { bids: [{ bidder: 'appnexus', params: {} }] },
        { bids: [{ bidder: 'rubicon', params: {} }] },
      ];
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      // Each ad unit should have trustedServer added
      for (const unit of adUnits) {
        const hasTsBidder = unit.bids.some((b: TestBid) => b.bidder === 'trustedServer');
        expect(hasTsBidder).toBe(true);
      }

      const trustedServerBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer');
      expect(trustedServerBid.params.bidderParams).toEqual({ appnexus: {} });
      expect(adUnits[0].bids.map((b: TestBid) => b.bidder)).toEqual(['trustedServer']);
      expect(adUnits[1].bids.map((b: TestBid) => b.bidder)).toEqual(['trustedServer']);

      // Should call through to original requestBids
      expect(mockRequestBids).toHaveBeenCalled();
    });

    it('does not duplicate trustedServer if already present', () => {
      const pbjs = installPrebidNpm();

      const adUnits = [{ bids: [{ bidder: 'trustedServer', params: {} }] }];
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      const tsCount = adUnits[0].bids.filter((b: TestBid) => b.bidder === 'trustedServer').length;
      expect(tsCount).toBe(1);
    });

    it('folds only authoritative routes across mixed client, PBS, APS, and standard demand', () => {
      testWindow.__tsjs_prebid = {
        serverSideBidders: ['pbsRoute', 'standardRoute'],
        clientSideBidders: ['exampleBrowser'],
      };
      const pbjs = installPrebidNpm();

      const adUnits = [
        {
          bids: [
            { bidder: 'exampleBrowser', params: { placement: 'browser' } },
            { bidder: 'pbsRoute', params: { placement: 'pbs' } },
            { bidder: 'aps', params: { slot: 'aps' } },
            { bidder: 'standardRoute', params: { placement: 'standard' } },
            { bidder: 'pbs-provider-id', params: { forbidden: true } },
          ],
        },
      ];
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      const trustedServerBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer');
      expect(trustedServerBid?.params?.bidderParams).toEqual({
        pbsRoute: { placement: 'pbs' },
        standardRoute: { placement: 'standard' },
      });
      expect(adUnits[0].bids.map((b: TestBid) => b.bidder)).toEqual([
        'exampleBrowser',
        'aps',
        'pbs-provider-id',
        'trustedServer',
      ]);
    });

    it('preserves prototype-named server-side bidders as owned JSON properties', () => {
      testWindow.__tsjs_prebid = { serverSideBidders: ['__proto__'] };
      const pbjs = installPrebidNpm();
      const adUnits = [
        {
          bids: [{ bidder: '__proto__', params: { placement: 'server-owned' } }],
        },
      ];

      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      const trustedServerBid = adUnits[0].bids.find((bid) => bid.bidder === 'trustedServer');
      const bidderParams = trustedServerBid?.params?.bidderParams as Record<string, unknown>;
      expect(Object.prototype.hasOwnProperty.call(bidderParams, '__proto__')).toBe(true);
      expect(bidderParams['__proto__']).toEqual({ placement: 'server-owned' });
      expect(JSON.parse(JSON.stringify(bidderParams))).toEqual(
        Object.fromEntries([['__proto__', { placement: 'server-owned' }]])
      );
      expect(adUnits[0].bids.map((bid) => bid.bidder)).toEqual(['trustedServer']);
    });

    it('does not let returned bidder aliases or APS renderer aliases affect folding', () => {
      testWindow.__tsjs_prebid = { serverSideBidders: ['configuredRoute'] };
      const pbjs = installPrebidNpm();
      const adUnits = [
        {
          bids: [
            { bidder: 'configuredRoute', params: { placement: 1 } },
            { bidder: 'alternateReturnedSeat', params: { placement: 2 } },
            { bidder: 'apsRendererAlias', params: { placement: 3 } },
          ],
        },
      ];

      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      const trustedServerBid = adUnits[0].bids.find((bid) => bid.bidder === 'trustedServer');
      expect(trustedServerBid?.params?.bidderParams).toEqual({
        configuredRoute: { placement: 1 },
      });
      expect(adUnits[0].bids.map((bid) => bid.bidder)).toEqual([
        'alternateReturnedSeat',
        'apsRendererAlias',
        'trustedServer',
      ]);
    });

    it('preserves captured bidder params when requestBids runs twice on the same ad unit', () => {
      const pbjs = installPrebidNpm();

      // First auction: inline server-side params supplied by the publisher.
      const adUnits = [
        {
          code: 'div-1',
          bids: [
            { bidder: 'appnexus', params: { placementId: 123 } },
            { bidder: 'rubicon', params: { accountId: 'abc' } },
          ],
        },
      ];
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      // Second auction (refresh/re-auction) with the SAME ad unit object: the
      // server-side bidder entries were already pruned, so the shim must not
      // overwrite the captured params with an empty object.
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      const trustedServerBid = adUnits[0].bids.find(
        (b: TestBid) => b.bidder === 'trustedServer'
      ) as TestBid;
      expect(trustedServerBid.params.bidderParams).toEqual({
        appnexus: { placementId: 123 },
        rubicon: { accountId: 'abc' },
      });
    });

    it('adds bids array to ad units that have none', () => {
      const pbjs = installPrebidNpm();

      const adUnits = [{ code: 'div-1' }] as TestAdUnit[];
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      expect(adUnits[0].bids).toHaveLength(1);
      expect(adUnits[0].bids[0].bidder).toBe('trustedServer');
    });

    it('normalizes a truthy non-array bids value without throwing', () => {
      const pbjs = installPrebidNpm();
      const adUnits = [
        { code: 'example-malformed-slot', bids: { malformed: true } },
      ] as TestAdUnit[];

      expect(() => pbjs.requestBids({ adUnits } as unknown as RequestBidsArg)).not.toThrow();

      expect(adUnits[0].bids).toEqual([
        { bidder: 'trustedServer', params: { storedRequest: false, bidderParams: {} } },
      ]);
    });

    it('preserves the empty stored-request envelope on initial and repeated requests', () => {
      const pbjs = installPrebidNpm();
      const adUnits = [
        {
          code: 'stored-slot',
          bids: [{ bidder: 'trustedServer', params: { bidderParams: {} } }],
        },
      ];

      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      expect(adUnits[0].bids).toEqual([{ bidder: 'trustedServer', params: { bidderParams: {} } }]);
    });

    it('includes zone from mediaTypes.banner.name in trustedServer params', () => {
      const pbjs = installPrebidNpm();

      const adUnits = [
        {
          code: 'ad-header-0',
          mediaTypes: { banner: { name: 'header', sizes: [[728, 90]] } },
          bids: [{ bidder: 'kargo', params: { placementId: '_abc' } }],
        },
        {
          code: 'ad-fixed_bottom-0',
          mediaTypes: { banner: { name: 'fixed_bottom', sizes: [[728, 90]] } },
          bids: [{ bidder: 'kargo', params: { placementId: '_def' } }],
        },
      ];
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      const tsBid0 = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
      expect(tsBid0.params.zone).toBe('header');

      const tsBid1 = adUnits[1].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
      expect(tsBid1.params.zone).toBe('fixed_bottom');
    });

    it('omits zone when mediaTypes.banner.name is not set', () => {
      const pbjs = installPrebidNpm();

      const adUnits = [
        {
          code: 'ad-header-0',
          mediaTypes: { banner: { sizes: [[300, 250]] } },
          bids: [{ bidder: 'appnexus', params: {} }],
        },
      ];
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      const tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
      expect(tsBid.params.zone).toBeUndefined();
    });

    it('omits zone when ad unit has no mediaTypes', () => {
      const pbjs = installPrebidNpm();

      const adUnits = [{ bids: [{ bidder: 'rubicon', params: {} }] }];
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      const tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
      expect(tsBid.params.zone).toBeUndefined();
    });

    it('clears stale zone when existing trustedServer bid is reused', () => {
      const pbjs = installPrebidNpm();

      const adUnits = [
        {
          code: 'ad-header-0',
          mediaTypes: { banner: { name: 'header', sizes: [[300, 250]] } },
          bids: [
            { bidder: 'trustedServer', params: { custom: 'keep' } },
            { bidder: 'kargo', params: { placementId: '_abc' } },
          ],
        },
      ];

      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      let tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
      expect(tsBid.params.zone).toBe('header');
      expect(tsBid.params.custom).toBe('keep');

      delete adUnits[0].mediaTypes.banner.name;
      pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

      tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
      expect(tsBid.params.zone).toBeUndefined();
      expect(tsBid.params.custom).toBe('keep');
    });

    it('falls back to pbjs.adUnits when requestObj has no adUnits', () => {
      const pbjs = installPrebidNpm();

      mockPbjs.adUnits = [{ bids: [{ bidder: 'openx', params: {} }] }] as TestAdUnit[];
      pbjs.requestBids({} as RequestBidsArg);

      const hasTsBidder = (mockPbjs.adUnits[0].bids ?? []).some(
        (b: TestBid) => b.bidder === 'trustedServer'
      );
      expect(hasTsBidder).toBe(true);
    });

    it('keeps auction capture callback-driven and refreshes an unchanged cookie', () => {
      const timer = vi.spyOn(globalThis, 'setInterval');
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'native.example', uids: [{ id: 'auction-native', atype: 1 }] },
      ]);
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      const pbjs = installPrebidNpm();
      expect(timer).not.toHaveBeenCalled();
      const request = () => pbjs.requestBids({ adUnits: [] } as unknown as RequestBidsArg);
      request();
      const value = document.cookie;
      const write = vi.spyOn(document, 'cookie', 'set');
      request();
      expect(document.cookie).toBe(value);
      expect(write).toHaveBeenCalledWith(expect.stringContaining('ts-eids='));
      expect(write).toHaveBeenCalledWith(expect.stringContaining('Max-Age=86400'));
    });

    it('syncs a structured ts-eids cookie after bidsBackHandler', () => {
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      mockGetUserIdsAsEids.mockReturnValue([
        {
          source: 'sharedid.org',
          uids: [
            { id: 'shared_123', atype: 3 },
            { id: 'shared_456', ext: { provider: 'example' } },
          ],
        },
      ]);

      const pbjs = installPrebidNpm();
      pbjs.requestBids({
        adUnits: [{ bids: [{ bidder: 'appnexus', params: {} }] }],
      } as unknown as RequestBidsArg);

      const cookieValue = document.cookie.match(/(?:^|; )ts-eids=([^;]+)/)?.[1];
      expect(cookieValue).toBeDefined();
      expect(JSON.parse(atob(cookieValue!))).toEqual([
        {
          source: 'sharedid.org',
          uids: [
            { id: 'shared_123', atype: 3 },
            { id: 'shared_456', ext: { provider: 'example' } },
          ],
        },
      ]);
    });

    it('syncs EIDs configured in ortb2.user.ext.eids to the ts-eids cookie', () => {
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
      ]);
      configureOrtb2Eids([{ source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] }]);

      const pbjs = installPrebidNpm();
      pbjs.requestBids({
        adUnits: [{ bids: [{ bidder: 'appnexus', params: {} }] }],
      } as unknown as RequestBidsArg);

      const cookieValue = document.cookie.match(/(?:^|; )ts-eids=([^;]+)/)?.[1];
      expect(cookieValue).toBeDefined();
      expect(JSON.parse(atob(cookieValue!))).toEqual([
        { source: 'sharedid.org', uids: [{ id: 'shared_123', atype: 1 }] },
        { source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] },
      ]);
    });

    it('syncs ortb2 EIDs to the ts-eids cookie when the User ID Module is not installed', () => {
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      configureOrtb2Eids([{ source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] }]);
      delete (mockPbjs as { getUserIdsAsEids?: unknown }).getUserIdsAsEids;

      try {
        const pbjs = installPrebidNpm();
        pbjs.requestBids({
          adUnits: [{ bids: [{ bidder: 'appnexus', params: {} }] }],
        } as unknown as RequestBidsArg);

        const cookieValue = document.cookie.match(/(?:^|; )ts-eids=([^;]+)/)?.[1];
        expect(cookieValue).toBeDefined();
        expect(JSON.parse(atob(cookieValue!))).toEqual([
          { source: 'liveramp.com', uids: [{ id: 'envelope_abc', atype: 3 }] },
        ]);
      } finally {
        mockPbjs.getUserIdsAsEids = mockGetUserIdsAsEids;
      }
    });

    it('preserves an opaque LiveRamp envelope in the ts-eids cookie', () => {
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      mockGetUserIdsAsEids.mockReturnValue([
        {
          source: 'liveramp.com',
          uids: [{ id: 'opaque-test-envelope', atype: 3 }],
        },
      ]);

      const pbjs = installPrebidNpm();
      pbjs.requestBids({
        adUnits: [{ bids: [{ bidder: 'appnexus', params: {} }] }],
      } as unknown as RequestBidsArg);

      const cookieValue = document.cookie.match(/(?:^|; )ts-eids=([^;]+)/)?.[1];
      expect(cookieValue).toBeDefined();
      expect(JSON.parse(atob(cookieValue!))).toEqual([
        {
          source: 'liveramp.com',
          uids: [{ id: 'opaque-test-envelope', atype: 3 }],
        },
      ]);
    });

    it('trims an oversized ts-eids cookie deterministically and logs which sources were dropped', () => {
      const debugSpy = vi.spyOn(log, 'debug').mockImplementation(() => {});
      const warnSpy = vi.spyOn(log, 'warn').mockImplementation(() => {});
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      // A long uid value per source makes the encoded payload exceed
      // MAX_EID_COOKIE_BYTES (3072) once several sources are present, the
      // same way a real page with many ID modules would.
      const longUid = 'x'.repeat(400);
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'id5-sync.com', uids: [{ id: longUid, atype: 1 }] },
        { source: 'liveramp.com', uids: [{ id: longUid, atype: 3 }] },
        { source: 'criteo.com', uids: [{ id: longUid, atype: 1 }] },
        { source: 'uidapi.com', uids: [{ id: longUid, atype: 3 }] },
        { source: 'pubcid.org', uids: [{ id: longUid, atype: 1 }] },
        { source: 'sharedid.org', uids: [{ id: longUid, atype: 1 }] },
        { source: 'dropped.example', uids: [{ id: longUid, atype: 1 }] },
      ]);

      const pbjs = installPrebidNpm();
      pbjs.requestBids({
        adUnits: [{ bids: [{ bidder: 'appnexus', params: {} }] }],
      } as unknown as RequestBidsArg);

      const cookieValue = document.cookie.match(/(?:^|; )ts-eids=([^;]+)/)?.[1];
      expect(cookieValue).toBeDefined();
      expect(cookieValue!.length).toBeLessThanOrEqual(3072);

      const persistedSources = (JSON.parse(atob(cookieValue!)) as Array<{ source: string }>).map(
        (eid) => eid.source
      );
      expect(persistedSources).not.toContain('dropped.example');
      expect(persistedSources).toContain('id5-sync.com');

      const loggedMessage = debugSpy.mock.calls
        .map((call) => call.at(-1))
        .find(
          (arg): arg is string => typeof arg === 'string' && arg.includes('ts-eids cookie exceeded')
        );
      expect(loggedMessage).toBeDefined();
      expect(loggedMessage).toContain('dropped.example');
      expect(warnSpy).not.toHaveBeenCalledWith(expect.stringContaining('ts-eids cookie exceeded'));
    });

    it('logs a source whose UIDs were partially trimmed but retained', () => {
      const debugSpy = vi.spyOn(log, 'debug').mockImplementation(() => {});
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      // A single source with many UIDs is trimmed down to fit rather than
      // dropped outright — it stays in the payload, but with fewer UIDs.
      const longUid = 'x'.repeat(400);
      mockGetUserIdsAsEids.mockReturnValue([
        {
          source: 'id5-sync.com',
          uids: Array.from({ length: 10 }, (_, i) => ({ id: `${longUid}${i}`, atype: 1 })),
        },
      ]);

      const pbjs = installPrebidNpm();
      pbjs.requestBids({
        adUnits: [{ bids: [{ bidder: 'appnexus', params: {} }] }],
      } as unknown as RequestBidsArg);

      const cookieValue = document.cookie.match(/(?:^|; )ts-eids=([^;]+)/)?.[1];
      expect(cookieValue).toBeDefined();

      const persisted = JSON.parse(atob(cookieValue!)) as Array<{
        source: string;
        uids: unknown[];
      }>;
      expect(persisted.map((eid) => eid.source)).toContain('id5-sync.com');
      const persistedSource = persisted.find((eid) => eid.source === 'id5-sync.com');
      expect(persistedSource!.uids.length).toBeLessThan(10);

      const loggedMessage = debugSpy.mock.calls
        .map((call) => call.at(-1))
        .find(
          (arg): arg is string => typeof arg === 'string' && arg.includes('ts-eids cookie exceeded')
        );
      expect(loggedMessage).toBeDefined();
      expect(loggedMessage).toContain('trimmed uids from sources: id5-sync.com');
    });

    it('reports a source trimmed and then dropped only as dropped', () => {
      const debugSpy = vi.spyOn(log, 'debug').mockImplementation(() => {});
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      // The tail source has several UIDs that are each too large to fit: the
      // trimmer first removes UIDs from it, then drops it entirely.
      const hugeUid = 'y'.repeat(2500);
      mockGetUserIdsAsEids.mockReturnValue([
        { source: 'id5-sync.com', uids: [{ id: 'kept', atype: 1 }] },
        {
          source: 'dropped.example',
          uids: Array.from({ length: 3 }, (_, i) => ({ id: `${hugeUid}${i}`, atype: 1 })),
        },
      ]);

      const pbjs = installPrebidNpm();
      pbjs.requestBids({
        adUnits: [{ bids: [{ bidder: 'appnexus', params: {} }] }],
      } as unknown as RequestBidsArg);

      const cookieValue = document.cookie.match(/(?:^|; )ts-eids=([^;]+)/)?.[1];
      expect(cookieValue).toBeDefined();
      const persistedSources = (JSON.parse(atob(cookieValue!)) as Array<{ source: string }>).map(
        (eid) => eid.source
      );
      expect(persistedSources).toEqual(['id5-sync.com']);

      const loggedMessage = debugSpy.mock.calls
        .map((call) => call.at(-1))
        .find(
          (arg): arg is string => typeof arg === 'string' && arg.includes('ts-eids cookie exceeded')
        );
      expect(loggedMessage).toBeDefined();
      expect(loggedMessage).toContain('dropped sources: dropped.example');
      expect(loggedMessage).not.toContain('trimmed uids from sources');
    });

    it('clears ts-eids cookie after bidsBackHandler when no current EIDs remain', () => {
      document.cookie = `ts-eids=${btoa(JSON.stringify([{ source: 'sharedid.org', uids: [{ id: 'stale' }] }]))}`;
      mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
        opts?.bidsBackHandler?.();
      });
      mockGetUserIdsAsEids.mockReturnValue([]);

      const pbjs = installPrebidNpm();
      pbjs.requestBids({
        adUnits: [{ bids: [{ bidder: 'appnexus', params: {} }] }],
      } as unknown as RequestBidsArg);

      expect(document.cookie).toBe('');
    });
  });
});

describe('prebid/installPrebidNpm with server-injected config', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockPbjs.requestBids = mockRequestBids;
    mockPbjs.adUnits = [];
    mockGetUserIdsAsEids.mockReset();
    mockGetUserIdsAsEids.mockReturnValue([]);
    document.cookie = 'ts-eids=; Path=/; Max-Age=0';
    delete testWindow.__tsjs_prebid;
  });

  afterEach(() => {
    delete testWindow.__tsjs_prebid;
  });

  it('reads timeout and debug from window.__tsjs_prebid', () => {
    testWindow.__tsjs_prebid = { timeout: 1500, debug: true };

    installPrebidNpm();

    expect(mockSetConfig).toHaveBeenCalledWith(
      expect.objectContaining({ debug: true, bidderTimeout: 1500 })
    );
  });

  it('keeps browser timeout and debug independent from multiple PBS routes', () => {
    testWindow.__tsjs_prebid = {
      timeout: 1750,
      debug: false,
      serverSideBidders: ['pbsPrimaryRoute', 'pbsSecondaryRoute'],
    };

    installPrebidNpm();

    expect(mockSetConfig).toHaveBeenCalledWith({ debug: false, bidderTimeout: 1750 });
  });

  it('explicit config overrides server-injected values', () => {
    testWindow.__tsjs_prebid = { timeout: 1500, debug: true };

    installPrebidNpm({ timeout: 3000, debug: false });

    expect(mockSetConfig).toHaveBeenCalledWith(
      expect.objectContaining({ debug: false, bidderTimeout: 3000 })
    );
  });

  it('works with no config argument and no injected config', () => {
    installPrebidNpm();

    expect(mockSetConfig).toHaveBeenCalledWith(expect.objectContaining({ debug: false }));
  });
});

describe('prebid/installRefreshHandler', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockRequestBids.mockReset();
    mockPbjs.requestBids = mockRequestBids;
    mockPbjs.adUnits = [];
    mockPbjs.setTargetingForGPTAsync = undefined;
    testWindow.tsjs = undefined;
    delete testWindow.googletag;
    testWindow.__tsjs_prebid = {
      serverSideBidders: ['appnexus', 'rubicon', 'kargo', 'openx', 'exampleServer'],
    };
    document.body.replaceChildren();
  });

  afterEach(() => {
    testWindow.tsjs = undefined;
    delete testWindow.googletag;
    delete testWindow.__tsjs_prebid;
    document.body.replaceChildren();
  });

  function attachTestSlot(code: string): void {
    const element = document.createElement('div');
    element.id = code;
    document.body.appendChild(element);
  }

  it('wraps refresh when the publisher bootstraps GPT after installation', () => {
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-late-gpt'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = { refresh: originalRefresh, getSlots: vi.fn(() => [gptSlot]) };

    // The installer runs as the first pbjs.que entry, before the publisher's
    // first queue callback has created googletag.
    installRefreshHandler(750);

    // Publisher bootstrap in a later callback, then GPT loads and drains cmd.
    type LateGoogletag = { cmd: Array<() => void>; pubads?: () => typeof pubads };
    const lateWindow = window as unknown as { googletag?: LateGoogletag };
    lateWindow.googletag = lateWindow.googletag || { cmd: [] };
    const googletag = lateWindow.googletag;
    googletag.cmd = googletag.cmd || [];
    googletag.pubads = () => pubads;
    const queued = googletag.cmd.splice(0);
    queued.forEach((fn) => fn());

    pubads.refresh();

    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        timeout: 750,
        adUnits: [expect.objectContaining({ code: 'div-late-gpt' })],
      })
    );
  });

  it('builds refresh ad units from injected slot metadata', () => {
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-homepage-header'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'homepage_header_ad',
          gam_unit_path: '/123/homepage',
          div_id: 'div-ad-homepage-header',
          formats: [
            [970, 250],
            [728, 90],
          ],
          targeting: { zone: 'homepage', pos: 'atf' },
        },
      ],
    };

    installRefreshHandler(750);
    pubads.refresh();

    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        timeout: 750,
        adUnits: [
          expect.objectContaining({
            code: 'div-ad-homepage-header',
            mediaTypes: {
              banner: {
                name: 'homepage',
                sizes: [
                  [970, 250],
                  [728, 90],
                ],
              },
            },
            bids: [{ bidder: 'trustedServer', params: { storedRequest: false, zone: 'homepage' } }],
          }),
        ],
      })
    );
  });

  it('resolves the exact slot when div_ids share a prefix', () => {
    // Regression: a single find() with a startsWith() clause returned the
    // first slot whose div_id is a prefix of the element id. With div_ids
    // "div-ad" and "div-ad-header", refreshing the "div-ad-header" element
    // must resolve to the header slot, not the shorter prefix slot.
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-header'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'prefix_ad',
          gam_unit_path: '/123/prefix',
          div_id: 'div-ad',
          formats: [[300, 250]],
          targeting: { zone: 'prefix' },
        },
        {
          id: 'header_ad',
          gam_unit_path: '/123/header',
          div_id: 'div-ad-header',
          formats: [[970, 250]],
          targeting: { zone: 'header' },
        },
      ],
    };

    installRefreshHandler(750);
    pubads.refresh();

    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        adUnits: [
          expect.objectContaining({
            code: 'div-ad-header',
            mediaTypes: {
              banner: {
                name: 'header',
                sizes: [[970, 250]],
              },
            },
          }),
        ],
      })
    );
  });

  it('scopes the GPT targeting call to the refreshed slot code', () => {
    const setTargetingForGPTAsync = vi.fn();
    mockPbjs.setTargetingForGPTAsync = setTargetingForGPTAsync;
    // Run the bidsBackHandler synchronously so the targeting call fires.
    mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
      opts?.bidsBackHandler?.();
    });
    const originalRefresh = vi.fn();
    // Only the header slot is refreshed; the footer slot must be untouched.
    const headerSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-header'),
      getTargeting: vi.fn(() => []),
      clearTargeting: vi.fn().mockReturnThis(),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [headerSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'header_ad',
          gam_unit_path: '/123/header',
          div_id: 'div-ad-header',
          formats: [[728, 90]],
          targeting: { zone: 'header' },
        },
        {
          id: 'footer_ad',
          gam_unit_path: '/123/footer',
          div_id: 'div-ad-footer',
          formats: [[728, 90]],
          targeting: { zone: 'footer' },
        },
      ],
    };

    installRefreshHandler(750);
    pubads.refresh([headerSlot]);

    expect(setTargetingForGPTAsync).toHaveBeenCalledTimes(1);
    expect(setTargetingForGPTAsync).toHaveBeenCalledWith(['div-ad-header']);
    expect(originalRefresh).toHaveBeenCalledWith([headerSlot], undefined);

    mockPbjs.setTargetingForGPTAsync = undefined;
  });

  it('includes every browser-owned bidder in refresh ad units', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['rubicon'],
      serverSideBidders: ['appnexus', 'exampleServer', 'kargo'],
    };
    // Original publisher ad unit carries a client-side rubicon bid.
    mockPbjs.adUnits = [
      {
        code: 'div-ad-homepage-header',
        bids: [
          { bidder: 'trustedServer', params: {} },
          { bidder: 'rubicon', params: { accountId: 1, siteId: 2, zoneId: 3 } },
          { bidder: 'publisherBrowserBidder', params: { placement: 'browser' } },
        ],
      },
    ];
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-homepage-header'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'homepage_header_ad',
          gam_unit_path: '/123/homepage',
          div_id: 'div-ad-homepage-header',
          formats: [[728, 90]],
          targeting: { zone: 'homepage' },
        },
      ],
    };

    installRefreshHandler(750);
    pubads.refresh();

    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        adUnits: [
          expect.objectContaining({
            code: 'div-ad-homepage-header',
            bids: [
              { bidder: 'trustedServer', params: { zone: 'homepage' } },
              { bidder: 'rubicon', params: { accountId: 1, siteId: 2, zoneId: 3 } },
              { bidder: 'publisherBrowserBidder', params: { placement: 'browser' } },
            ],
          }),
        ],
      })
    );

    delete testWindow.__tsjs_prebid;
    mockPbjs.adUnits = [];
  });

  /**
   * Runs one GPT refresh with the auction off and returns the ad units that
   * reached Prebid. The shim is installed so refresh units pass through it.
   */
  function refreshWithAuctionOff(originalBids: TestBid[]): TestAdUnit[] {
    testWindow.__tsjs_prebid = {
      auctionEnabled: false,
      serverSideBidders: [],
      clientSideBidders: ['rubicon'],
    };
    mockPbjs.adUnits = [{ code: 'div-ad-homepage-header', bids: originalBids }];
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-homepage-header'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = {
      refresh: vi.fn(),
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'homepage_header_ad',
          gam_unit_path: '/123/homepage',
          div_id: 'div-ad-homepage-header',
          formats: [[728, 90]],
          targeting: { zone: 'homepage' },
        },
      ],
    };

    installPrebidNpm();
    installRefreshHandler(750);
    pubads.refresh();

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    return (mockRequestBids.mock.calls[0][0] as { adUnits: TestAdUnit[] }).adUnits;
  }

  it('refresh auctions with the auction off request no trustedServer bid', () => {
    const refreshAdUnits = refreshWithAuctionOff([
      { bidder: 'trustedServer', params: {} },
      { bidder: 'rubicon', params: { accountId: 1, siteId: 2, zoneId: 3 } },
    ]);

    expect(refreshAdUnits).toEqual([
      expect.objectContaining({
        code: 'div-ad-homepage-header',
        bids: [{ bidder: 'rubicon', params: { accountId: 1, siteId: 2, zoneId: 3 } }],
      }),
    ]);

    mockPbjs.adUnits = [];
  });

  it('refresh auctions with the auction off keep an alias bid as browser demand but build no request for it', () => {
    const refreshAdUnits = refreshWithAuctionOff([
      { bidder: 'trustedServer', params: {} },
      { bidder: 'rubicon', params: { accountId: 1, siteId: 2, zoneId: 3 } },
      { bidder: 'exampleAlias', params: {} },
    ]);

    expect(refreshAdUnits).toEqual([
      expect.objectContaining({
        code: 'div-ad-homepage-header',
        bids: [
          { bidder: 'rubicon', params: { accountId: 1, siteId: 2, zoneId: 3 } },
          { bidder: 'exampleAlias', params: {} },
        ],
      }),
    ]);

    const spec = mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec;
    const aliasBid = refreshAdUnits[0].bids?.find((bid) => bid.bidder === 'exampleAlias');
    expect(spec.buildRequests([{ adUnitCode: 'div-ad-homepage-header', ...aliasBid }])).toEqual([]);

    mockPbjs.adUnits = [];
  });

  it('preserves raw server-side bidder params in refresh ad units', () => {
    // Original publisher ad unit carries an inline server-side appnexus bid that
    // the initial auction has not yet folded into the trustedServer bid.
    mockPbjs.adUnits = [
      {
        code: 'div-ad-homepage-header',
        bids: [{ bidder: 'appnexus', params: { placementId: 12345 } }],
      },
    ];
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-homepage-header'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'homepage_header_ad',
          gam_unit_path: '/123/homepage',
          div_id: 'div-ad-homepage-header',
          formats: [[728, 90]],
          targeting: { zone: 'homepage' },
        },
      ],
    };

    installRefreshHandler(750);
    pubads.refresh();

    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        adUnits: [
          expect.objectContaining({
            code: 'div-ad-homepage-header',
            bids: [
              {
                bidder: 'trustedServer',
                params: {
                  storedRequest: false,
                  zone: 'homepage',
                  bidderParams: { appnexus: { placementId: 12345 } },
                },
              },
            ],
          }),
        ],
      })
    );

    mockPbjs.adUnits = [];
  });

  it('recovers params and client-side bids for container-backed slots by injected div_id', () => {
    // A TS-owned GPT slot may be defined on `${div_id}-container`, but the
    // publisher's Prebid ad unit is keyed by the inner div_id. The synthetic
    // refresh code stays the GPT element id (so GPT can match it), while params
    // and client-side bids are recovered from the injected div_id candidate.
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['rubicon'],
      serverSideBidders: ['appnexus', 'exampleServer', 'kargo'],
    };
    mockPbjs.adUnits = [
      {
        code: 'div-ad-x',
        bids: [
          { bidder: 'appnexus', params: { placementId: 12345 } },
          { bidder: 'rubicon', params: { accountId: 1 } },
        ],
      },
    ];
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-x-container'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'x_ad',
          gam_unit_path: '/123/x',
          div_id: 'div-ad-x',
          formats: [[728, 90]],
          targeting: { zone: 'homepage' },
        },
      ],
    };

    installRefreshHandler(750);
    pubads.refresh();

    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        adUnits: [
          expect.objectContaining({
            // Synthetic refresh code stays the GPT element id, not the div_id.
            code: 'div-ad-x-container',
            bids: [
              {
                bidder: 'trustedServer',
                params: {
                  storedRequest: false,
                  zone: 'homepage',
                  bidderParams: { appnexus: { placementId: 12345 } },
                },
              },
              { bidder: 'rubicon', params: { accountId: 1 } },
            ],
          }),
        ],
      })
    );

    delete testWindow.__tsjs_prebid;
    mockPbjs.adUnits = [];
  });

  it('recovers server-side bidder params already folded onto the original trustedServer bid', () => {
    // After the initial auction, the requestBids shim has folded the publisher's
    // server-side params into the original ad unit's trustedServer bid. A later
    // refresh must still recover them by code.
    mockPbjs.adUnits = [
      {
        code: 'div-ad-homepage-header',
        bids: [
          {
            bidder: 'trustedServer',
            params: { bidderParams: { appnexus: { placementId: 12345 } } },
          },
        ],
      },
    ];
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-homepage-header'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'homepage_header_ad',
          gam_unit_path: '/123/homepage',
          div_id: 'div-ad-homepage-header',
          formats: [[728, 90]],
          targeting: { zone: 'homepage' },
        },
      ],
    };

    installRefreshHandler(750);
    pubads.refresh();

    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        adUnits: [
          expect.objectContaining({
            code: 'div-ad-homepage-header',
            bids: [
              {
                bidder: 'trustedServer',
                params: {
                  zone: 'homepage',
                  bidderParams: { appnexus: { placementId: 12345 } },
                },
              },
            ],
          }),
        ],
      })
    );

    mockPbjs.adUnits = [];
  });

  it('auctions refreshed TS initial slots and clears stale TS targeting before refresh', () => {
    const originalRefresh = vi.fn();
    const slotTargeting = new Map<string, string[]>([
      ['ts_initial', ['1']],
      ['zone', ['homepage']],
    ]);
    const clearTargeting = vi.fn((key: string) => {
      slotTargeting.delete(key);
    });
    const setTargeting = vi.fn((key: string, value: string | string[]) => {
      slotTargeting.set(key, Array.isArray(value) ? value : [value]);
    });
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-homepage-header'),
      getTargeting: vi.fn((key: string) => slotTargeting.get(key) ?? []),
      getSizes: vi.fn(() => [
        { getWidth: () => 970, getHeight: () => 250 },
        { getWidth: () => 728, getHeight: () => 90 },
      ]),
      clearTargeting,
      setTargeting,
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    const setTargetingForGPTAsync = vi.fn(() => {
      gptSlot.setTargeting('ts', 'prebid-value');
    });
    mockPbjs.setTargetingForGPTAsync = setTargetingForGPTAsync;
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      adSlots: [
        {
          id: 'homepage_header_ad',
          gam_unit_path: '/123/homepage',
          div_id: 'div-ad-homepage-header',
          formats: [
            [970, 250],
            [728, 90],
          ],
          targeting: { zone: 'homepage' },
        },
      ],
    };

    installRefreshHandler(750);
    pubads.refresh([gptSlot]);

    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        timeout: 750,
        adUnits: [
          expect.objectContaining({
            code: 'div-ad-homepage-header',
            mediaTypes: {
              banner: {
                name: 'homepage',
                sizes: [
                  [970, 250],
                  [728, 90],
                ],
              },
            },
            bids: [{ bidder: 'trustedServer', params: { storedRequest: false, zone: 'homepage' } }],
          }),
        ],
      })
    );
    expect(clearTargeting).toHaveBeenCalledWith('ts_initial');
    expect(clearTargeting).toHaveBeenCalledWith('hb_pb');
    expect(clearTargeting).toHaveBeenCalledWith('hb_bidder');
    expect(clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(clearTargeting).toHaveBeenCalledWith('hb_cache_host');
    expect(clearTargeting).toHaveBeenCalledWith('hb_cache_path');
    expect(clearTargeting).not.toHaveBeenCalledWith('ts');
    expect(originalRefresh).not.toHaveBeenCalled();

    const bidsBackHandler = mockRequestBids.mock.calls[0][0].bidsBackHandler;
    bidsBackHandler();

    expect(setTargetingForGPTAsync).toHaveBeenCalled();
    expect(setTargetingForGPTAsync.mock.invocationCallOrder[0]).toBeLessThan(
      originalRefresh.mock.invocationCallOrder[0]
    );
    expect(slotTargeting.get('ts')).toEqual(['prebid-value']);
    expect(originalRefresh).toHaveBeenCalledWith([gptSlot], undefined);
  });

  it('passes an explicitly excluded path directly to GPT after clearing stale targeting', () => {
    const originalRefresh = vi.fn();
    const clearTargeting = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-tracking'),
      getAdUnitPath: vi.fn(() => '/123/trackingonly'),
      getTargeting: vi.fn(() => []),
      clearTargeting,
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.__tsjs_prebid = {
      excludedGamAdUnitPathSuffixes: ['/trackingonly'],
    };
    const options = { changeCorrelator: false };

    installRefreshHandler(750);
    pubads.refresh([gptSlot], options);

    expect(mockRequestBids).not.toHaveBeenCalled();
    expect(clearTargeting).toHaveBeenCalledWith('ts_initial');
    expect(clearTargeting).toHaveBeenCalledWith('hb_pb');
    expect(clearTargeting).toHaveBeenCalledWith('hb_bidder');
    expect(clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(clearTargeting).toHaveBeenCalledWith('hb_cache_host');
    expect(clearTargeting).toHaveBeenCalledWith('hb_cache_path');
    expect(originalRefresh).toHaveBeenCalledWith([gptSlot], options);
  });

  it('passes an all-excluded global refresh directly to GPT', () => {
    const originalRefresh = vi.fn();
    const trackingSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-tracking'),
      getAdUnitPath: vi.fn(() => '/123/trackingonly'),
      getTargeting: vi.fn(() => []),
      clearTargeting: vi.fn(),
    };
    const measurementSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-measurement'),
      getAdUnitPath: vi.fn(() => '/123/measurement-only'),
      getTargeting: vi.fn(() => []),
      clearTargeting: vi.fn(),
    };
    const targetSlots = [trackingSlot, measurementSlot];
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => targetSlots),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.__tsjs_prebid = {
      excludedGamAdUnitPathSuffixes: ['/trackingonly', '/measurement-only'],
    };
    const options = { changeCorrelator: false };

    installRefreshHandler(750);
    pubads.refresh(undefined, options);

    expect(mockRequestBids).not.toHaveBeenCalled();
    expect(trackingSlot.clearTargeting).toHaveBeenCalled();
    expect(measurementSlot.clearTargeting).toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledWith(undefined, options);
  });

  it('auctions eligible slots and refreshes every slot in a mixed global refresh', () => {
    const setTargetingForGPTAsync = vi.fn();
    mockPbjs.setTargetingForGPTAsync = setTargetingForGPTAsync;
    mockRequestBids.mockImplementation((opts?: { bidsBackHandler?: () => void }) => {
      opts?.bidsBackHandler?.();
    });
    const originalRefresh = vi.fn();
    const displaySlot = {
      getSlotElementId: vi.fn(() => 'div-ad-display'),
      getAdUnitPath: vi.fn(() => '/123/content'),
      getTargeting: vi.fn(() => []),
      clearTargeting: vi.fn(),
    };
    const trackingSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-tracking'),
      getAdUnitPath: vi.fn(() => '/123/trackingonly'),
      getTargeting: vi.fn(() => []),
      clearTargeting: vi.fn(),
    };
    const targetSlots = [displaySlot, trackingSlot];
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => targetSlots),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.__tsjs_prebid = {
      excludedGamAdUnitPathSuffixes: ['/trackingonly'],
    };

    installRefreshHandler(750);
    pubads.refresh();

    expect(displaySlot.clearTargeting).toHaveBeenCalled();
    expect(trackingSlot.clearTargeting).toHaveBeenCalled();
    expect(mockRequestBids).toHaveBeenCalledWith(
      expect.objectContaining({
        adUnits: [expect.objectContaining({ code: 'div-ad-display' })],
      })
    );
    expect(setTargetingForGPTAsync).toHaveBeenCalledWith(['div-ad-display']);
    expect(originalRefresh).toHaveBeenCalledWith(targetSlots, undefined);

    mockPbjs.setTargetingForGPTAsync = undefined;
  });

  it.each([
    ['a missing path getter', {}],
    ['a non-string path', { getAdUnitPath: vi.fn(() => 123) }],
    [
      'a throwing path getter',
      {
        getAdUnitPath: vi.fn(() => {
          throw new Error('path unavailable');
        }),
      },
    ],
  ])('fails open to an auction for %s', (_description, pathBehavior) => {
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-display'),
      getTargeting: vi.fn(() => []),
      ...pathBehavior,
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.__tsjs_prebid = {
      excludedGamAdUnitPathSuffixes: ['/trackingonly'],
    };

    installRefreshHandler(750);
    pubads.refresh([gptSlot]);

    expect(mockRequestBids).toHaveBeenCalled();
    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it.each([
    ['an empty suffix', ['']],
    ['a non-array suffix list', {}],
  ])('ignores %s from injected config and runs the refresh auction', (_description, suffixes) => {
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-display'),
      getAdUnitPath: vi.fn(() => '/123/content'),
      getTargeting: vi.fn(() => []),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.__tsjs_prebid = { excludedGamAdUnitPathSuffixes: suffixes };

    installRefreshHandler(750);
    pubads.refresh([gptSlot]);

    expect(mockRequestBids).toHaveBeenCalled();
    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it.each(['/123/TrackingOnly', '/123/trackingonly/'])(
    'uses literal case-sensitive suffix matching for %s',
    (adUnitPath) => {
      const originalRefresh = vi.fn();
      const gptSlot = {
        getSlotElementId: vi.fn(() => 'div-ad-display'),
        getAdUnitPath: vi.fn(() => adUnitPath),
        getTargeting: vi.fn(() => []),
      };
      const pubads = {
        refresh: originalRefresh,
        getSlots: vi.fn(() => [gptSlot]),
      };
      testWindow.googletag = {
        cmd: { push: (fn: () => void) => fn() },
        pubads: () => pubads,
      };
      testWindow.__tsjs_prebid = {
        excludedGamAdUnitPathSuffixes: ['/trackingonly'],
      };

      installRefreshHandler(750);
      pubads.refresh([gptSlot]);

      expect(mockRequestBids).toHaveBeenCalled();
      expect(originalRefresh).not.toHaveBeenCalled();
    }
  );

  it('passes the adInit internal refresh straight to GPT without a client-side auction', () => {
    const originalRefresh = vi.fn();
    const clearTargeting = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-homepage-header'),
      getTargeting: vi.fn(() => []),
      clearTargeting,
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = { adInitRefreshInProgress: true };

    installRefreshHandler(750);
    pubads.refresh([gptSlot]);

    expect(mockRequestBids).not.toHaveBeenCalled();
    expect(clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledWith([gptSlot], undefined);
  });

  it('runs a client-side auction for publisher refreshes after adInit completes', () => {
    const originalRefresh = vi.fn();
    const gptSlot = {
      getSlotElementId: vi.fn(() => 'div-ad-homepage-header'),
      getTargeting: vi.fn(() => []),
      clearTargeting: vi.fn(),
    };
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [gptSlot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = { adInitRefreshInProgress: false };

    installRefreshHandler(750);
    pubads.refresh([gptSlot]);

    expect(mockRequestBids).toHaveBeenCalled();
    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it('keeps nested Prebid refreshes Prebid-only and restores the diagnostics context', () => {
    const listeners = new Map<string, (event: { slot: object }) => void>();
    const store = new GptDiagnosticsStore({ defer: () => undefined });
    const explicitSlot = {
      getSlotElementId: () => 'nested-explicit',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const bareSlot = {
      getSlotElementId: () => 'nested-bare',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    let throwRefresh = false;
    let getSlots: () => object[] = () => [];
    const originalRefresh = vi.fn((slots?: unknown[]) => {
      for (const slot of slots ?? getSlots()) listeners.get('slotRequested')?.({ slot });
      if (throwRefresh) throw new Error('delegated refresh failed');
      return 'delegated refresh result';
    });
    const pubads = {
      addEventListener: vi.fn((name: string, listener: (event: { slot: object }) => void) => {
        listeners.set(name, listener);
      }),
      refresh: originalRefresh,
      getSlots: vi.fn(() => [bareSlot]),
    };
    getSlots = pubads.getSlots;
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      gptDiagnosticsRecorder: {
        recordPrebidRefresh: (slots: object[]) => store.recordPrebidRefresh(slots),
      },
    };

    new GptDiagnosticsObserver(store).install();
    installRefreshHandler(750);
    const pbjs = installPrebidNpm();

    const prepareDelivery = (code: string) => {
      if (!document.getElementById(code)) attachTestSlot(code);
      mockRequestBids.mockImplementationOnce((options) => {
        options.bidsBackHandler?.();
      });
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: vi.fn(),
      } as unknown as RequestBidsArg);
    };

    prepareDelivery('nested-explicit');
    expect(pubads.refresh([explicitSlot])).toBe('delegated refresh result');
    expect(store.snapshot().slots[0].requests[0].requestPath).toBe('prebid_refresh');
    expect(Object.hasOwn(testWindow.tsjs as object, 'prebidRefreshDispatchInProgress')).toBe(false);

    prepareDelivery('nested-bare');
    expect(pubads.refresh()).toBe('delegated refresh result');
    expect(store.snapshot().slots[1].requests[0].requestPath).toBe('prebid_refresh');
    expect(Object.hasOwn(testWindow.tsjs as object, 'prebidRefreshDispatchInProgress')).toBe(false);

    prepareDelivery('nested-explicit');
    throwRefresh = true;
    expect(() => pubads.refresh([explicitSlot])).toThrow('delegated refresh failed');
    expect(Object.hasOwn(testWindow.tsjs as object, 'prebidRefreshDispatchInProgress')).toBe(false);

    testWindow.tsjs = {
      adInitRefreshInProgress: true,
      gptDiagnosticsRecorder: {
        recordPrebidRefresh: (slots: object[]) => store.recordPrebidRefresh(slots),
      },
    };
    throwRefresh = false;
    expect(pubads.refresh([explicitSlot])).toBe('delegated refresh result');
    expect(store.snapshot().slots[0].requests[2].requestPath).toBe('unattributed');
  });

  it.each([
    { order: 'diagnostics observer first', diagnosticsFirst: true, expectedPath: 'prebid_refresh' },
    { order: 'Prebid wrapper first', diagnosticsFirst: false, expectedPath: 'competing' },
  ])(
    'attributes a Prebid-consumed refresh as $expectedPath when installed with the $order',
    ({ diagnosticsFirst, expectedPath }) => {
      const listeners = new Map<string, (event: { slot: object }) => void>();
      const store = new GptDiagnosticsStore({ defer: () => undefined });
      const slot = {
        getSlotElementId: () => 'install-order',
        getTargeting: () => [],
        clearTargeting: vi.fn(),
      };
      const originalRefresh = vi.fn((slots?: unknown[]) => {
        for (const refreshed of slots ?? []) listeners.get('slotRequested')?.({ slot: refreshed });
        return 'delegated refresh result';
      });
      const pubads = {
        addEventListener: vi.fn((name: string, listener: (event: { slot: object }) => void) => {
          listeners.set(name, listener);
        }),
        refresh: originalRefresh as (slots?: unknown[], opts?: unknown) => unknown,
        getSlots: vi.fn(() => [slot]),
      };
      testWindow.googletag = {
        cmd: { push: (fn: () => void) => fn() },
        pubads: () => pubads,
      };
      testWindow.tsjs = {
        gptDiagnosticsRecorder: {
          recordPrebidRefresh: (slots: object[]) => store.recordPrebidRefresh(slots),
        },
      };

      // Only the bundle evaluation order enforces this today, so pin both
      // outcomes: the diagnostics wrapper must sit inside the Prebid one to see
      // the dispatch context that marks a refresh as Prebid's.
      if (diagnosticsFirst) {
        new GptDiagnosticsObserver(store).install();
        installRefreshHandler(750);
      } else {
        installRefreshHandler(750);
        new GptDiagnosticsObserver(store).install();
      }
      const pbjs = installPrebidNpm();
      attachTestSlot('install-order');
      mockRequestBids.mockImplementationOnce((options) => options.bidsBackHandler?.());
      pbjs.requestBids({
        adUnits: [{ code: 'install-order', bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: vi.fn(),
      } as unknown as RequestBidsArg);

      pubads.refresh([slot]);

      expect(store.snapshot().slots[0].requests[0].requestPath).toBe(expectedPath);
    }
  );

  it('keeps the outer dispatch context set across a nested Prebid refresh', () => {
    const store = new GptDiagnosticsStore({ defer: () => undefined });
    const slot = {
      getSlotElementId: () => 'nested-reentrant',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const contextAfterInner: Array<boolean | undefined> = [];
    let reentered = false;
    const originalRefresh = vi.fn(() => {
      if (!reentered) {
        reentered = true;
        pubads.refresh([slot]);
        contextAfterInner.push(
          (testWindow.tsjs as { prebidRefreshDispatchInProgress?: boolean })
            .prebidRefreshDispatchInProgress
        );
      }
      return 'delegated refresh result';
    });
    const pubads = {
      refresh: originalRefresh as (slots?: unknown[], opts?: unknown) => unknown,
      getSlots: vi.fn(() => [slot]),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    testWindow.tsjs = {
      gptDiagnosticsRecorder: {
        recordPrebidRefresh: (slots: object[]) => store.recordPrebidRefresh(slots),
      },
    };

    const pbjs = installPrebidNpm();
    installRefreshHandler(750);
    attachTestSlot('nested-reentrant');
    mockRequestBids.mockImplementation((options) => options.bidsBackHandler?.());
    pbjs.requestBids({
      adUnits: [{ code: 'nested-reentrant', bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: vi.fn(),
    } as unknown as RequestBidsArg);

    expect(pubads.refresh([slot])).toBe('delegated refresh result');
    // The inner dispatch owns the flag while it runs and must hand it back, or
    // the observer would stop attributing every later publisher refresh.
    expect(contextAfterInner).toEqual([true]);
    expect(
      originalRefresh,
      'the nested refresh must reach the delegated call'
    ).toHaveBeenCalledTimes(2);
    expect(Object.hasOwn(testWindow.tsjs as object, 'prebidRefreshDispatchInProgress')).toBe(false);
  });

  it('restores diagnostics context when its setter mutates and then throws', () => {
    const slot = {
      getSlotElementId: () => 'mutating-context-setter',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const originalRefresh = vi.fn();
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => [slot]),
    };
    const contextTarget: Record<string, unknown> = {};
    let throwAfterMutation = true;
    testWindow.tsjs = new Proxy(contextTarget, {
      set(target, property, value) {
        Reflect.set(target, property, value);
        if (property === 'prebidRefreshDispatchInProgress' && throwAfterMutation) {
          throwAfterMutation = false;
          throw new Error('example mutating context setter failure');
        }
        return true;
      },
    });
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    mockRequestBids.mockImplementation((options) => options.bidsBackHandler?.());

    installPrebidNpm();
    installRefreshHandler(750);
    pubads.refresh([slot]);
    pubads.refresh([slot]);

    expect(originalRefresh).toHaveBeenCalledTimes(2);
    expect(
      Object.prototype.hasOwnProperty.call(contextTarget, 'prebidRefreshDispatchInProgress')
    ).toBe(false);
  });
});

describe('prebid publisher snapshots and delivery refreshes', () => {
  let deliveryAdIds = new WeakMap<object, string>();
  let installedGptSlots: Array<Record<string, unknown>> = [];
  let auctionSequence = 0;

  beforeEach(() => {
    vi.clearAllMocks();
    deliveryAdIds = new WeakMap();
    installedGptSlots = [];
    auctionSequence = 0;
    mockRequestBids.mockReset();
    mockPbjs.requestBids = mockRequestBids;
    mockPbjs.removeAdUnit = mockRemoveAdUnit;
    delete (mockPbjs as unknown as Record<string, unknown>).__tsRemoveAdUnitWrapped;
    mockPbjs.adUnits = [];
    mockGetUserIdsAsEids.mockReset();
    mockGetUserIdsAsEids.mockReturnValue([]);
    mockPbjs.setTargetingForGPTAsync = undefined;
    testWindow.__tsjs_prebid = {
      serverSideBidders: ['exampleServer', 'exampleFallback'],
    };
    testWindow.tsjs = undefined;
    delete testWindow.googletag;
    document.body.replaceChildren();
  });

  afterEach(() => {
    delete testWindow.__tsjs_prebid;
    testWindow.tsjs = undefined;
    delete testWindow.googletag;
    document.body.replaceChildren();
  });

  function installGpt(slots: Array<Record<string, unknown>>) {
    installedGptSlots = slots;
    for (const slot of slots) {
      if (!slot || typeof slot !== 'object') continue;
      const elementId = slot.getSlotElementId?.();
      if (typeof elementId === 'string' && elementId && !document.getElementById(elementId)) {
        const element = document.createElement('div');
        element.id = elementId;
        document.body.appendChild(element);
      }
      const originalGetTargeting = slot.getTargeting?.bind(slot);
      slot.getTargeting = (key: string) => {
        const deliveryAdId = deliveryAdIds.get(slot);
        if (key === 'hb_adid' && deliveryAdId) return [deliveryAdId];
        return originalGetTargeting?.(key) ?? [];
      };
    }

    const originalRefresh = vi.fn();
    const pubads = {
      refresh: originalRefresh,
      getSlots: vi.fn(() => slots),
    };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    installRefreshHandler(640);
    return { originalRefresh, pubads };
  }

  function refreshAdUnitFromLastRequest():
    | (Record<string, unknown> & { code?: string; bids?: TestBid[] })
    | undefined {
    const lastCall = mockRequestBids.mock.calls[mockRequestBids.mock.calls.length - 1];
    return lastCall?.[0]?.adUnits?.[0];
  }

  it.each([
    {},
    { storedRequest: true },
    { storedRequest: false },
    { storedRequest: null },
    { storedRequest: 'false' },
    { storedRequest: 1 },
    { storedRequest: [] },
    { storedRequest: { invalid: true } },
  ])(
    'preserves authored intent in snapshot refresh JSON and lets live intent replace it: %j',
    (intent) => {
      const code = 'example-stored-intent';
      const slot = {
        getSlotElementId: () => `${code}-container`,
        getTargeting: () => [],
        getSizes: () => [[300, 250]],
        clearTargeting: vi.fn(),
      };
      testWindow.tsjs = {
        adSlots: [{ id: 'example', div_id: code, formats: [[300, 250]], targeting: {} }],
      };
      const { pubads } = installGpt([slot]);
      const pbjs = installPrebidNpm();
      const spec = mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec;
      const unit = {
        code,
        bids: [
          { bidder: 'trustedServer', params: { bidderParams: {}, ...intent } },
          { bidder: 'exampleBrowser', params: { placement: 'browser' } },
        ],
      };
      pbjs.requestBids({ adUnits: [unit] } as unknown as RequestBidsArg);
      const refreshParams = () => {
        pubads.refresh([slot]);
        const refresh = refreshAdUnitFromLastRequest();
        expect(refresh.code).toBe(`${code}-container`);
        expect(refresh.bids[1]).toEqual({
          bidder: 'exampleBrowser',
          params: { placement: 'browser' },
        });
        const wire = JSON.parse(
          spec.buildRequests([
            { adUnitCode: refresh.code, mediaTypes: refresh.mediaTypes, ...refresh.bids[0] },
          ]).data
        );
        return wire.adUnits[0].bids[0].params;
      };
      expect(mockPbjs.adUnits).toEqual([]);
      expect(refreshParams()).toEqual({ bidderParams: {}, ...intent });
      expect(refreshParams()).toEqual({ bidderParams: {}, ...intent });
      // Live omission is authoritative, even when a prior snapshot explicitly opted in.
      mockPbjs.adUnits = [
        {
          code,
          bids: [
            { bidder: 'trustedServer', params: { bidderParams: {}, storedRequest: true } },
            unit.bids[1],
          ],
        },
      ];
      expect(refreshParams()).toEqual({ bidderParams: {}, storedRequest: true });
      mockPbjs.adUnits = [
        { code, bids: [{ bidder: 'trustedServer', params: { bidderParams: {} } }, unit.bids[1]] },
      ];
      expect(refreshParams()).toEqual({ bidderParams: {} });
      mockPbjs.adUnits = [
        {
          code,
          bids: [
            { bidder: 'trustedServer', params: { bidderParams: {}, storedRequest: false } },
            unit.bids[1],
          ],
        },
      ];
      expect(refreshParams()).toEqual({ bidderParams: {}, storedRequest: false });
    }
  );

  it('omits explicitly undefined stored intent from snapshot and live refresh JSON', () => {
    const code = 'example-undefined-refresh-intent';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const pbjs = installPrebidNpm();
    const spec = mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec;
    const unit = {
      code,
      bids: [
        {
          bidder: 'trustedServer',
          params: { bidderParams: {}, storedRequest: undefined },
        },
      ],
    };
    const readRefresh = () => {
      pubads.refresh([slot]);
      const refresh = refreshAdUnitFromLastRequest();
      return JSON.parse(
        spec.buildRequests([
          { adUnitCode: refresh.code, mediaTypes: refresh.mediaTypes, ...refresh.bids[0] },
        ]).data
      ).adUnits[0].bids[0].params;
    };

    pbjs.requestBids({ adUnits: [unit] } as unknown as RequestBidsArg);
    for (let call = 0; call < 2; call++) {
      const params = readRefresh();
      expect(params).toEqual({ bidderParams: {} });
      expect(params).not.toHaveProperty('storedRequest');
    }

    mockPbjs.adUnits = [unit];
    const liveParams = readRefresh();
    expect(liveParams).toEqual({ bidderParams: {} });
    expect(liveParams).not.toHaveProperty('storedRequest');
  });

  it('snapshots invalid authored intent immutably and defaults unrecovered refresh JSON to false', () => {
    const code = 'example-intent-snapshot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const pbjs = installPrebidNpm();
    const spec = mockRegisterBidAdapter.mock.calls[0][2] as TestAdapterSpec;
    const readRefresh = () => {
      pubads.refresh([slot]);
      const refresh = refreshAdUnitFromLastRequest();
      return JSON.parse(
        spec.buildRequests([
          { adUnitCode: refresh.code, mediaTypes: refresh.mediaTypes, ...refresh.bids[0] },
        ]).data
      ).adUnits[0].bids[0].params;
    };
    expect(readRefresh()).toEqual({ bidderParams: {}, storedRequest: false });
    const invalid = { nested: ['original'] };
    pbjs.requestBids({
      adUnits: [
        {
          code,
          bids: [{ bidder: 'trustedServer', params: { bidderParams: {}, storedRequest: invalid } }],
        },
      ],
    } as unknown as RequestBidsArg);
    invalid.nested[0] = 'mutated';
    expect(readRefresh()).toEqual({ bidderParams: {}, storedRequest: { nested: ['original'] } });
  });

  function completePublisherAuction(
    opts?: { adUnits?: Array<{ code?: string }>; bidsBackHandler?: (...args: unknown[]) => void },
    options: { auctionId?: string; applyTargeting?: boolean } = {}
  ): void {
    const auctionId = options.auctionId ?? `example-auction-${auctionSequence++}`;
    const bidResponses: Record<string, { bids: Array<Record<string, unknown>> }> = {};

    for (const unit of opts?.adUnits ?? []) {
      if (!unit.code) continue;
      const adId = `${auctionId}-${unit.code}`;
      bidResponses[unit.code] = {
        bids: [{ adId, adUnitCode: unit.code, auctionId }],
      };
      if (options.applyTargeting !== false) {
        const slot = installedGptSlots.find((candidate) => {
          const elementId = candidate?.getSlotElementId?.();
          return elementId === unit.code || elementId === `${unit.code}-container`;
        });
        if (slot) deliveryAdIds.set(slot, adId);
      }
    }

    opts?.bidsBackHandler?.(bidResponses, false, auctionId);
  }

  it('suppresses every publisher auction registered before the first TS delivery', () => {
    const element = document.createElement('div');
    element.id = 'overlapping-first-impression';
    document.body.appendChild(element);
    const ts = {} as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, element, 100);
    const first = registerPublisherFirstImpressionAuctions(ts, [element.id], 101).get(element.id);
    const second = registerPublisherFirstImpressionAuctions(ts, [element.id], 102).get(element.id);

    expect(consumePublisherFirstImpressionDelivery(ts, first, 103)).toBe(true);
    expect(consumePublisherFirstImpressionDelivery(ts, second, 104)).toBe(true);
    expect(registerPublisherFirstImpressionAuctions(ts, [element.id], 105).size).toBe(1);

    element.remove();
  });

  it('keeps a pending TS render protected beyond the lease and repeated consumption', () => {
    const element = document.createElement('div');
    element.id = 'example-slow-render';
    document.body.appendChild(element);
    const ts = {} as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, element, 100);
    observeFirstImpressionGptLifecycle(ts, element, 'requested', 101);
    const token = registerPublisherFirstImpressionAuctions(ts, [element.id], 6000).get(element.id);
    expect(consumePublisherFirstImpressionDelivery(ts, token, 6001)).toBe(true);
    expect(consumePublisherFirstImpressionDelivery(ts, token, 6002)).toBe(true);
    const laterToken = registerPublisherFirstImpressionAuctions(ts, [element.id], 6003).get(
      element.id
    )!;
    releasePublisherFirstImpressionAuction(ts, laterToken, 6003);
    expect(registerPublisherFirstImpressionAuctions(ts, [element.id], 6003).size).toBe(1);
    expect(consumePublisherFirstImpressionDelivery(ts, laterToken, 6003)).toBe(true);
    observeFirstImpressionGptLifecycle(ts, element, 'rendered', 6004);
    observeFirstImpressionGptLifecycle(ts, element, 'requested', 6005);
    expect(ts.firstImpression?.slots[element.id]?.phase).toBe('rendered');
    expect(registerPublisherFirstImpressionAuctions(ts, [element.id], 6006).size).toBe(0);
    expect(consumePublisherFirstImpressionDelivery(ts, token, 6007)).toBe(true);
  });

  it.each(['publisher', 'synthetic', 'excluded'])(
    'keeps %s refreshes suppressed beyond token capacity until render',
    (kind) => {
      const code = 'example-capacity-slot';
      const slot = {
        getSlotElementId: () => code,
        getAdUnitPath: () => '/123/trackingonly',
        getTargeting: () => [],
        getSizes: () => [[300, 250]],
        clearTargeting: vi.fn(),
        setTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
      const element = document.getElementById(code)!;
      const claim = claimFirstImpressionForTrustedServer(ts, element)!;
      observeFirstImpressionGptLifecycle(ts, element, 'requested');
      if (kind === 'excluded')
        testWindow.__tsjs_prebid = { excludedGamAdUnitPathSuffixes: ['/trackingonly'] };
      mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
      const pbjs = installPrebidNpm();
      for (let index = 0; index < 40; index++) {
        if (kind === 'publisher') {
          pbjs.requestBids({
            adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
            bidsBackHandler: () => pubads.refresh([slot]),
          } as unknown as RequestBidsArg);
        } else pubads.refresh([slot]);
        expect(originalRefresh).not.toHaveBeenCalled();
      }
      expect(Object.keys(claim.publisherAuctions)).toHaveLength(16);
      observeFirstImpressionGptLifecycle(ts, element, 'rendered');
      deliveryAdIds.delete(slot);
      pubads.refresh([slot]);
      expect(originalRefresh).toHaveBeenCalledOnce();
    }
  );

  it.each(['replace', 'navigate'])(
    'bounds completed overflow auctions without refresh until %s',
    (contextChange) => {
      const code = 'example-pending-overflow';
      const slot = {
        getSlotElementId: () => code,
        getTargeting: () => [],
        getSizes: () => [[300, 250]],
        clearTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
      const element = document.getElementById(code)!;
      const claim = claimFirstImpressionForTrustedServer(ts, element)!;
      observeFirstImpressionGptLifecycle(ts, element, 'requested');
      mockRequestBids.mockImplementation((opts) =>
        completePublisherAuction(opts, { applyTargeting: false })
      );
      const pbjs = installPrebidNpm();
      // Observe the retained collection without exposing a runtime API for tests.
      const mapSet = vi.spyOn(Map.prototype, 'set');
      const requestPublisher = () =>
        pbjs.requestBids({
          adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
          bidsBackHandler: vi.fn(),
        } as unknown as RequestBidsArg);
      requestPublisher();
      const registrationCall = mapSet.mock.calls.findIndex(([key, value]) => {
        const pending = value as { adUnitCode?: string; retainUntilContextChange?: boolean };
        return (
          typeof key === 'number' &&
          pending?.adUnitCode === code &&
          pending.retainUntilContextChange === true
        );
      });
      expect(registrationCall).toBeGreaterThanOrEqual(0);
      const registrations = mapSet.mock.contexts[registrationCall] as Map<number, unknown>;
      mapSet.mockRestore();
      for (let index = 1; index < 2200; index++) requestPublisher();
      expect(registrations.size).toBeLessThanOrEqual(16);
      expect(Object.keys(claim.publisherAuctions)).toHaveLength(16);
      expect(originalRefresh).not.toHaveBeenCalled();

      observeFirstImpressionGptLifecycle(ts, element, 'rendered');
      // Consume the latest overflow delivery, then an evicted bid ID repeatedly.
      for (const index of [
        ...Array.from({ length: 15 }, (_, index) => index + 1),
        2199,
        ...Array.from({ length: 20 }, () => 16),
        17,
      ]) {
        deliveryAdIds.set(slot, `example-auction-${index}-${code}`);
        pubads.refresh([slot]);
        expect(originalRefresh).not.toHaveBeenCalled();
      }
      deliveryAdIds.delete(slot);
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => pubads.refresh([slot]),
      } as unknown as RequestBidsArg);
      expect(originalRefresh).toHaveBeenCalledOnce();

      if (contextChange === 'navigate') ts.navGeneration = 1;
      else {
        const replacement = document.createElement('div');
        replacement.id = code;
        element.replaceWith(replacement);
      }
      pubads.refresh([slot]);
      expect(originalRefresh).toHaveBeenCalledTimes(2);
      expect(registrations.size).toBe(0);
    },
    15000
  );

  it('restores an outer overflow denial after a nested code-only callback', () => {
    const code = 'example-nested-overflow';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    const element = document.getElementById(code)!;
    claimFirstImpressionForTrustedServer(ts, element);
    const auctions: Array<Parameters<typeof completePublisherAuction>[0]> = [];
    mockRequestBids.mockImplementation((opts) => auctions.push(opts));
    const pbjs = installPrebidNpm();
    for (let index = 0; index < 18; index++) {
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler:
          index === 16
            ? () => {
                auctions[17]!.bidsBackHandler?.({}, false, 'example-inner-overflow');
                pubads.refresh([slot]);
              }
            : () => pubads.refresh([slot]),
      } as unknown as RequestBidsArg);
    }
    observeFirstImpressionGptLifecycle(ts, element, 'rendered');
    auctions[16]!.bidsBackHandler?.({}, false, 'example-outer-overflow');
    expect(originalRefresh).not.toHaveBeenCalled();
    expect(mockRequestBids).toHaveBeenCalledTimes(18);
  });

  it('retires a shared denial after all exact overflow deliveries are consumed', () => {
    const code = 'example-consumed-overflow';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    const element = document.getElementById(code)!;
    claimFirstImpressionForTrustedServer(ts, element);
    mockRequestBids.mockImplementation((opts) =>
      completePublisherAuction(opts, { applyTargeting: false })
    );
    const pbjs = installPrebidNpm();
    for (let index = 0; index < 17; index++) {
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      } as unknown as RequestBidsArg);
    }
    observeFirstImpressionGptLifecycle(ts, element, 'rendered');
    for (let index = 16; index >= 0; index--) {
      deliveryAdIds.set(slot, `example-auction-${index}-${code}`);
      pubads.refresh([slot]);
      expect(originalRefresh).not.toHaveBeenCalled();
    }
    deliveryAdIds.delete(slot);
    pubads.refresh([slot]);
    expect(originalRefresh).toHaveBeenCalledOnce();
  });

  it('keeps registration open when a losing publisher callback throws', () => {
    const code = 'example-throwing-overlap';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    const element = document.getElementById(code)!;
    claimFirstImpressionForTrustedServer(ts, element);
    observeFirstImpressionGptLifecycle(ts, element, 'requested');
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();
    expect(() =>
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => {
          throw new Error('example callback failure');
        },
      } as unknown as RequestBidsArg)
    ).toThrow('example callback failure');
    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => pubads.refresh([slot]),
    } as unknown as RequestBidsArg);
    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it.each(['before render', 'after render', 'after a later refresh'])(
    'suppresses an overlapping publisher callback %s, including repeated callbacks',
    (completion) => {
      const code = 'example-render-overlap';
      const slot = {
        getSlotElementId: () => code,
        getTargeting: () => [],
        getSizes: () => [[300, 250]],
        clearTargeting: vi.fn(),
        setTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
      const element = document.getElementById(code)!;
      const claim = claimFirstImpressionForTrustedServer(ts, element)!;
      claim.targeting = { hb_adid: 'example-initial-ad' };
      observeFirstImpressionGptLifecycle(ts, element, 'requested');
      mockRequestBids.mockImplementation(() => undefined);
      const pbjs = installPrebidNpm();
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => pubads.refresh([slot]),
      } as unknown as RequestBidsArg);
      const overlap = mockRequestBids.mock.calls.at(-1)![0];
      if (completion !== 'before render') {
        observeFirstImpressionGptLifecycle(ts, element, 'rendered');
      }
      if (completion === 'after a later refresh') {
        mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
        pubads.refresh([slot]);
        expect(originalRefresh).toHaveBeenCalledOnce();
        slot.setTargeting.mockClear();
      }
      const accepted = originalRefresh.mock.calls.length;
      completePublisherAuction(overlap);
      completePublisherAuction(overlap);
      expect(originalRefresh).toHaveBeenCalledTimes(accepted);
      if (completion !== 'before render') expect(slot.setTargeting).not.toHaveBeenCalled();
    }
  );

  it('suppresses a correlated TS-owned delivery after the five-second lease', () => {
    const element = document.createElement('div');
    element.id = 'late-first-impression';
    document.body.appendChild(element);
    const ts = {} as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, element, 100);
    const token = registerPublisherFirstImpressionAuctions(ts, [element.id], 101).get(element.id);

    expect(consumePublisherFirstImpressionDelivery(ts, token, 5_102)).toBe(true);

    element.remove();
  });

  it('rejects a connected claim whose element is no longer canonical for its ID', () => {
    const element = document.createElement('div');
    element.id = 'replaced-canonical-element';
    document.body.appendChild(element);
    const ts = {} as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, element, 100);
    const token = registerPublisherFirstImpressionAuctions(ts, [element.id], 101).get(element.id);
    const replacement = document.createElement('div');
    replacement.id = element.id;
    document.body.insertBefore(replacement, element);

    expect(document.getElementById(element.id)).toBe(replacement);
    expect(consumePublisherFirstImpressionDelivery(ts, token, 102)).toBe(false);
    expect(ts.firstImpression?.slots[element.id]).toBeUndefined();

    replacement.remove();
    element.remove();
  });

  it('prunes a claim stored under a registry key that does not match its slot element ID', () => {
    const element = document.createElement('div');
    element.id = 'malformed-registry-key-slot';
    document.body.appendChild(element);
    const ts = {} as TsjsApi;
    const claim = claimFirstImpressionForTrustedServer(ts, element, 100)!;
    delete ts.firstImpression!.slots[element.id];
    ts.firstImpression!.slots['wrong-registry-key'] = claim;

    expect(firstImpressionClaim(ts, element)).toBeUndefined();
    expect(ts.firstImpression!.slots['wrong-registry-key']).toBeUndefined();

    element.remove();
  });

  it('rejects a connected same-ID TS claim from a foreign document', () => {
    const element = document.createElement('div');
    element.id = 'foreign-document-claim-slot';
    document.body.appendChild(element);
    const foreignDocument = document.implementation.createHTMLDocument('foreign');
    const foreignElement = foreignDocument.createElement('div');
    foreignElement.id = element.id;
    foreignDocument.body.appendChild(foreignElement);
    const ts = {} as TsjsApi;
    const claim = claimFirstImpressionForTrustedServer(ts, element, 100)!;
    const token = registerPublisherFirstImpressionAuctions(ts, [element.id], 101).get(element.id);
    claim.element = foreignElement;

    expect(foreignElement.isConnected).toBe(true);
    expect(consumePublisherFirstImpressionDelivery(ts, token, 102)).toBe(false);
    expect(ts.firstImpression?.slots[element.id]).toBeUndefined();
    expect(claimFirstImpressionForTrustedServer(ts, element, 103)?.element).toBe(element);

    element.remove();
  });

  it('prunes an ordinary expired publisher registration without a reserved fallback', () => {
    const element = document.createElement('div');
    element.id = 'ordinary-expired-publisher-slot';
    document.body.appendChild(element);
    const ts = {} as TsjsApi;
    const token = registerPublisherFirstImpressionAuctions(ts, [element.id], 100).get(element.id);

    expect(consumePublisherFirstImpressionDelivery(ts, token, 5_101)).toBe(false);
    expect(ts.firstImpression?.slots[element.id]).toBeUndefined();

    element.remove();
  });

  it('clears a failed fallback reservation before a later ordinary publisher claim expires', () => {
    vi.useFakeTimers();
    vi.setSystemTime(100);
    try {
      const element = document.createElement('div');
      element.id = 'failed-fallback-reservation-slot';
      document.body.appendChild(element);
      const ts = {} as TsjsApi;
      const originalToken = registerPublisherFirstImpressionAuctions(ts, [element.id]).get(
        element.id
      );
      expect(originalToken).toBeDefined();
      expect(reservePublisherFirstImpressionFallback(ts, element)).toBe(true);

      vi.advanceTimersByTime(5_001);
      const fallbackClaim = claimFirstImpressionForTrustedServer(ts, element)!;
      expect(fallbackClaim.owner).toBe('trusted_server');
      expect(fallbackClaim.publisherAuctions[originalToken!]?.suppressDelivery).toBe(true);

      releaseTrustedServerFirstImpressionClaim(ts, element, fallbackClaim);
      expect(ts.firstImpression?.slots[element.id]).toBeUndefined();
      expect(ts.firstImpression?.fallbackSlots[element.id]).toBeUndefined();

      const laterToken = registerPublisherFirstImpressionAuctions(ts, [element.id]).get(element.id);
      expect(laterToken).toBeDefined();
      vi.advanceTimersByTime(5_001);
      expect(consumePublisherFirstImpressionDelivery(ts, laterToken)).toBe(false);
      expect(ts.firstImpression?.slots[element.id]).toBeUndefined();

      const freshClaim = claimFirstImpressionForTrustedServer(ts, element)!;
      expect(freshClaim.publisherAuctions).toEqual({});

      element.remove();
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it('reserves first impression while a publisher refresh auction is pending', () => {
    const code = 'pending-publisher-refresh-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    let completeRefresh: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      completeRefresh = opts.bidsBackHandler;
    });
    installPrebidNpm();

    pubads.refresh([slot]);

    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    expect(
      claimFirstImpressionForTrustedServer(ts, document.getElementById(code)!)
    ).toBeUndefined();
    expect(originalRefresh).not.toHaveBeenCalled();

    completeRefresh?.();

    expect(originalRefresh).toHaveBeenCalledOnce();
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('suppresses an original publisher delivery after the lease-boundary TS fallback', () => {
    vi.useFakeTimers();
    try {
      const code = 'lease-boundary-fallback-slot';
      const slot = {
        getSlotElementId: () => code,
        getTargeting: () => [],
        getSizes: () => [[300, 250]],
        clearTargeting: vi.fn(),
        setTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      let originalPublisherAuction: Parameters<typeof completePublisherAuction>[0];
      mockRequestBids.mockImplementation((options) => {
        if (!originalPublisherAuction) {
          originalPublisherAuction = options;
          return;
        }
        completePublisherAuction(options);
      });
      const pbjs = installPrebidNpm();
      const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
      ts.servicesEnabled = true;
      ts.adSlots = [
        {
          id: 'lease-boundary-fallback-ad',
          gam_unit_path: '/123/lease-boundary',
          div_id: code,
          formats: [[300, 250]],
          targeting: {},
        },
      ];
      ts.bids = {
        'lease-boundary-fallback-ad': {
          hb_pb: '1.00',
          hb_adid: 'trusted-server-fallback-ad',
        },
      };

      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => pubads.refresh([slot]),
      } as unknown as RequestBidsArg);
      installTsAdInit();
      ts.adInit!();

      vi.advanceTimersByTime(5001);
      observeFirstImpressionGptLifecycle(ts, document.getElementById(code)!, 'requested');
      expect(originalRefresh).toHaveBeenCalledOnce();
      expect(ts.firstImpression?.slots[code]?.owner).toBe('trusted_server');
      expect(ts.firstImpression?.fallbackSlots[code]).toBe(document.getElementById(code));
      expect(Object.values(ts.firstImpression?.slots[code]?.publisherAuctions ?? {})).toEqual([
        expect.objectContaining({ suppressDelivery: true }),
      ]);

      completePublisherAuction(originalPublisherAuction);
      expect(originalRefresh).toHaveBeenCalledOnce();

      observeFirstImpressionGptLifecycle(ts, document.getElementById(code)!, 'rendered');
      deliveryAdIds.delete(slot);
      pubads.refresh([slot]);
      expect(mockRequestBids).toHaveBeenCalledTimes(2);
      expect(originalRefresh).toHaveBeenCalledTimes(2);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it('suppresses a delayed publisher refresh when TS already owns first impression', () => {
    const code = 'pending-ts-owned-refresh-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
      setTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, document.getElementById(code)!);
    let completeRefresh: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      completeRefresh = opts.bidsBackHandler;
    });
    installPrebidNpm();

    pubads.refresh([slot]);
    expect(originalRefresh).not.toHaveBeenCalled();

    completeRefresh?.();

    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it('filters only the TS-owned slot from a delayed mixed publisher refresh', () => {
    const tsCode = 'pending-mixed-ts-slot';
    const publisherCode = 'pending-mixed-publisher-slot';
    const tsSlot = {
      getSlotElementId: () => tsCode,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
      setTargeting: vi.fn(),
    };
    const publisherSlot = {
      getSlotElementId: () => publisherCode,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([tsSlot, publisherSlot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, document.getElementById(tsCode)!);
    let completeRefresh: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      completeRefresh = opts.bidsBackHandler;
    });
    installPrebidNpm();

    pubads.refresh([tsSlot, publisherSlot]);
    completeRefresh?.();

    expect(originalRefresh).toHaveBeenCalledOnce();
    expect(originalRefresh).toHaveBeenCalledWith([publisherSlot], undefined);
  });

  it('filters a TS-owned excluded slot from a delayed mixed publisher refresh', () => {
    const eligibleCode = 'pending-mixed-eligible-slot';
    const excludedCode = 'pending-mixed-excluded-slot';
    const eligibleSlot = {
      getSlotElementId: () => eligibleCode,
      getAdUnitPath: () => '/123/content',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const excludedSlot = {
      getSlotElementId: () => excludedCode,
      getAdUnitPath: () => '/123/trackingonly',
      getTargeting: () => [],
      getSizes: () => [[1, 1]],
      clearTargeting: vi.fn(),
      setTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([eligibleSlot, excludedSlot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, document.getElementById(excludedCode)!);
    testWindow.__tsjs_prebid = { excludedGamAdUnitPathSuffixes: ['/trackingonly'] };
    let completeRefresh: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      completeRefresh = opts.bidsBackHandler;
    });
    installPrebidNpm();

    pubads.refresh([eligibleSlot, excludedSlot]);
    completeRefresh?.();

    expect(originalRefresh).toHaveBeenCalledOnce();
    expect(originalRefresh).toHaveBeenCalledWith([eligibleSlot], undefined);
  });

  it('drops delayed delivery and auction slots together after SPA navigation', () => {
    const deliveryCode = 'pending-navigation-delivery-slot';
    const auctionCode = 'pending-navigation-auction-slot';
    const deliverySlot = {
      getSlotElementId: () => deliveryCode,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const auctionSlot = {
      getSlotElementId: () => auctionCode,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([deliverySlot, auctionSlot]);
    let completeRefresh: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      if (opts?.adUnits?.[0]?.code === deliveryCode) {
        completePublisherAuction(opts);
      } else {
        completeRefresh = opts.bidsBackHandler;
      }
    });
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code: deliveryCode, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => pubads.refresh([deliverySlot, auctionSlot]),
    } as unknown as RequestBidsArg);
    ((testWindow.tsjs ??= {}) as unknown as TsjsApi).navGeneration = 1;
    completeRefresh?.();

    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it('drops a delayed publisher refresh after SPA navigation', () => {
    const code = 'pending-previous-navigation-refresh-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    let completeRefresh: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      completeRefresh = opts.bidsBackHandler;
    });
    installPrebidNpm();

    pubads.refresh([slot]);
    ((testWindow.tsjs ??= {}) as unknown as TsjsApi).navGeneration = 1;
    completeRefresh?.();

    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it('drops a delayed publisher refresh after physical element replacement', () => {
    const code = 'pending-replaced-refresh-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    let completeRefresh: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      completeRefresh = opts.bidsBackHandler;
    });
    installPrebidNpm();

    pubads.refresh([slot]);
    document.getElementById(code)?.remove();
    const replacement = document.createElement('div');
    replacement.id = code;
    document.body.appendChild(replacement);
    completeRefresh?.();

    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it('keeps a delayed bare refresh scoped to its captured slot list', () => {
    const firstCode = 'pending-bare-first-slot';
    const laterCode = 'pending-bare-later-slot';
    const firstSlot = {
      getSlotElementId: () => firstCode,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const laterSlot = {
      getSlotElementId: () => laterCode,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const slots = [firstSlot];
    const { originalRefresh, pubads } = installGpt(slots);
    let completeRefresh: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      completeRefresh = opts.bidsBackHandler;
    });
    installPrebidNpm();

    pubads.refresh();
    slots.push(laterSlot);
    completeRefresh?.();

    expect(originalRefresh).toHaveBeenCalledOnce();
    expect(originalRefresh).toHaveBeenCalledWith([firstSlot], undefined);
  });

  it('suppresses publisher auctions between the initial request and render', () => {
    const code = 'requested-ts-owned-refresh-slot';
    const element = document.createElement('div');
    element.id = code;
    document.body.appendChild(element);
    const ts = {} as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, element);
    observeFirstImpressionGptLifecycle(ts, element, 'requested');

    const token = registerPublisherFirstImpressionAuctions(ts, [code]).get(code);
    expect(consumePublisherFirstImpressionDelivery(ts, token)).toBe(true);
    expect(ts.firstImpression?.slots[code]?.publisherRegistrationClosed).not.toBe(true);
  });

  it('clears a stale GPT handoff when delegating a post-render publisher refresh', () => {
    const code = 'post-request-handoff-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    installedGptSlots = [slot];
    const nativeRefresh = vi.fn();
    const ts = (testWindow.tsjs = {} as unknown as PrebidTestWindow['tsjs']) as unknown as TsjsApi;
    const handoff = {
      gamUnitPath: '/123/post-request',
      formats: [[300, 250] as [number, number]],
      divIdPrefix: code,
      slotElementId: code,
      publisherClaimed: true,
      suppressPublisherDisplay: false,
      suppressPublisherRefresh: true,
    };
    ts.gptSlotHandoffs = { [code]: handoff };
    const innerRefresh = vi.fn((slots?: (typeof slot)[]) => {
      if (handoff.suppressPublisherRefresh) {
        handoff.suppressPublisherRefresh = false;
        return;
      }
      nativeRefresh(slots);
    });
    const pubads = { refresh: innerRefresh, getSlots: () => [slot] };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    const element = document.createElement('div');
    element.id = code;
    document.body.appendChild(element);
    claimFirstImpressionForTrustedServer(ts, element);
    observeFirstImpressionGptLifecycle(ts, element, 'rendered');
    installRefreshHandler(640);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    installPrebidNpm();

    pubads.refresh([slot]);

    expect(handoff.suppressPublisherRefresh).toBe(false);
    expect(nativeRefresh).toHaveBeenCalledWith([slot]);
  });

  it('suppresses an all-excluded refresh while the TS first impression is pending', () => {
    const code = 'pending-all-excluded-slot';
    const slot = {
      getSlotElementId: () => code,
      getAdUnitPath: () => '/123/trackingonly',
      getTargeting: () => [],
      getSizes: () => [[1, 1]],
      clearTargeting: vi.fn(),
      setTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, document.getElementById(code)!);
    testWindow.__tsjs_prebid = { excludedGamAdUnitPathSuffixes: ['/trackingonly'] };
    installPrebidNpm();

    pubads.refresh([slot]);

    expect(mockRequestBids).not.toHaveBeenCalled();
    expect(originalRefresh).not.toHaveBeenCalled();
  });

  it('delegates an all-excluded refresh after the TS first impression render', () => {
    const code = 'requested-all-excluded-slot';
    const slot = {
      getSlotElementId: () => code,
      getAdUnitPath: () => '/123/trackingonly',
      getTargeting: () => [],
      getSizes: () => [[1, 1]],
      clearTargeting: vi.fn(),
    };
    installedGptSlots = [slot];
    const nativeRefresh = vi.fn();
    const ts = (testWindow.tsjs = {} as unknown as PrebidTestWindow['tsjs']) as unknown as TsjsApi;
    const handoff = {
      gamUnitPath: '/123/trackingonly',
      formats: [[1, 1] as [number, number]],
      divIdPrefix: code,
      slotElementId: code,
      publisherClaimed: true,
      suppressPublisherDisplay: false,
      suppressPublisherRefresh: true,
    };
    ts.gptSlotHandoffs = { [code]: handoff };
    const innerRefresh = vi.fn((slots?: (typeof slot)[]) => {
      if (handoff.suppressPublisherRefresh) {
        handoff.suppressPublisherRefresh = false;
        return;
      }
      nativeRefresh(slots);
    });
    const pubads = { refresh: innerRefresh, getSlots: () => [slot] };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    const element = document.createElement('div');
    element.id = code;
    document.body.appendChild(element);
    claimFirstImpressionForTrustedServer(ts, element);
    observeFirstImpressionGptLifecycle(ts, element, 'rendered');
    testWindow.__tsjs_prebid = { excludedGamAdUnitPathSuffixes: ['/trackingonly'] };
    installRefreshHandler(640);
    installPrebidNpm();

    pubads.refresh([slot]);

    expect(mockRequestBids).not.toHaveBeenCalled();
    expect(handoff.suppressPublisherRefresh).toBe(false);
    expect(nativeRefresh).toHaveBeenCalledWith([slot]);
  });

  it('consumes late-handoff suppression when Prebid suppresses the same delivery', () => {
    const code = 'composed-suppression-slot';
    const element = document.createElement('div');
    element.id = code;
    document.body.appendChild(element);
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
      setTargeting: vi.fn(),
    };
    installedGptSlots = [slot];
    const nativeRefresh = vi.fn();
    const ts = (testWindow.tsjs = {} as unknown as PrebidTestWindow['tsjs']) as unknown as TsjsApi;
    const handoff = {
      gamUnitPath: '/123/composed',
      formats: [[300, 250] as [number, number]],
      divIdPrefix: code,
      slotElementId: code,
      publisherClaimed: true,
      suppressPublisherDisplay: false,
      suppressPublisherRefresh: true,
    };
    ts.gptSlotHandoffs = { [code]: handoff };
    const innerRefresh = vi.fn((slots?: (typeof slot)[]) => {
      if (handoff.suppressPublisherRefresh) {
        handoff.suppressPublisherRefresh = false;
        return;
      }
      nativeRefresh(slots);
    });
    const pubads = { refresh: innerRefresh, getSlots: () => [slot] };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    claimFirstImpressionForTrustedServer(ts, element);
    installRefreshHandler(640);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => pubads.refresh([slot]),
    } as unknown as RequestBidsArg);

    expect(handoff.suppressPublisherRefresh).toBe(false);
    expect(innerRefresh).not.toHaveBeenCalled();
    observeFirstImpressionGptLifecycle(ts, element, 'rendered');

    pubads.refresh([slot]);

    expect(nativeRefresh).toHaveBeenCalledWith([slot]);
  });

  it('forwards only unsuppressed excluded slots', () => {
    const suppressedCode = 'mixed-suppressed-slot';
    const excludedCode = 'mixed-excluded-slot';
    const suppressedSlot = {
      getSlotElementId: () => suppressedCode,
      getAdUnitPath: () => '/123/content',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
      setTargeting: vi.fn(),
    };
    const excludedSlot = {
      getSlotElementId: () => excludedCode,
      getAdUnitPath: () => '/123/trackingonly',
      getTargeting: () => [],
      getSizes: () => [[1, 1]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([suppressedSlot, excludedSlot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, document.getElementById(suppressedCode)!);
    testWindow.__tsjs_prebid = { excludedGamAdUnitPathSuffixes: ['/trackingonly'] };
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code: suppressedCode, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => pubads.refresh([suppressedSlot, excludedSlot]),
    } as unknown as RequestBidsArg);

    expect(originalRefresh).toHaveBeenCalledWith([excludedSlot], undefined);
  });

  it('rejects pending delivery state from a previous navigation', () => {
    const code = 'previous-navigation-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();
    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
    } as unknown as RequestBidsArg);
    ((testWindow.tsjs ??= {}) as unknown as TsjsApi).navGeneration = 1;

    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('rejects pending delivery state after physical element replacement', () => {
    const code = 'replaced-physical-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();
    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
    } as unknown as RequestBidsArg);
    document.getElementById(code)?.remove();
    const replacement = document.createElement('div');
    replacement.id = code;
    document.body.appendChild(replacement);

    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  function installPrebidRefreshDiagnostics(
    implementation?: (slots: Array<Record<string, unknown>>) => void
  ) {
    const recordPrebidRefresh = vi.fn(implementation);
    testWindow.tsjs = { gptDiagnosticsRecorder: { recordPrebidRefresh } };
    return recordPrebidRefresh;
  }

  it('suppresses one publisher delivery after TS claims first and allows a later refresh', () => {
    const code = 'example-ts-first-slot';
    const element = document.createElement('div');
    element.id = code;
    document.body.appendChild(element);
    try {
      const targeting = new Map<string, string | string[]>([
        ['ts_initial', '1'],
        ['hb_adid', 'example-ts-ad-id'],
        ['hb_pb', '1.25'],
      ]);
      const slot = {
        getSlotElementId: () => code,
        getTargeting: (key: string) => {
          const value = targeting.get(key);
          return value === undefined ? [] : Array.isArray(value) ? value : [value];
        },
        setTargeting: vi.fn((key: string, value: string | string[]) => {
          targeting.set(key, value);
          return slot;
        }),
        clearTargeting: vi.fn((key: string) => {
          targeting.delete(key);
          return slot;
        }),
        getSizes: () => [[300, 250]],
      };
      const ts = (testWindow.tsjs = {} as TsjsApi) as TsjsApi;
      const claim = claimFirstImpressionForTrustedServer(ts, element)!;
      claim.targeting = Object.fromEntries(targeting);
      const { originalRefresh, pubads } = installGpt([slot]);
      mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
      const pbjs = installPrebidNpm();

      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => pubads.refresh([slot], { changeCorrelator: false }),
      } as unknown as RequestBidsArg);

      expect(originalRefresh).not.toHaveBeenCalled();
      expect(slot.setTargeting).toHaveBeenCalledWith('ts_initial', '1');
      expect(slot.setTargeting).toHaveBeenCalledWith('hb_adid', 'example-ts-ad-id');
      expect(ts.firstImpression?.slots[code]?.publisherRegistrationClosed).not.toBe(true);
      observeFirstImpressionGptLifecycle(ts, element, 'rendered');

      pubads.refresh([slot], { changeCorrelator: false });

      expect(mockRequestBids).toHaveBeenCalledTimes(2);
      expect(originalRefresh).toHaveBeenCalledOnce();
      expect(originalRefresh).toHaveBeenCalledWith([slot], { changeCorrelator: false });
    } finally {
      element.remove();
    }
  });

  it('records a publisher delivery refresh immediately before its GPT request', () => {
    const slot = {
      getSlotElementId: () => 'example-delivery-marker',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const recordPrebidRefresh = installPrebidRefreshDiagnostics();
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        { code: 'example-delivery-marker', bids: [{ bidder: 'exampleServer', params: {} }] },
      ],
      bidsBackHandler: () => pubads.refresh([slot]),
    } as unknown as RequestBidsArg);

    expect(recordPrebidRefresh).toHaveBeenCalledTimes(1);
    expect(recordPrebidRefresh).toHaveBeenCalledWith([slot]);
    expect(recordPrebidRefresh.mock.invocationCallOrder[0]).toBeLessThan(
      originalRefresh.mock.invocationCallOrder[0]
    );
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('records a completed synthetic refresh immediately before its GPT request', () => {
    const slot = {
      getSlotElementId: () => 'example-synthetic-marker',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const recordPrebidRefresh = installPrebidRefreshDiagnostics();
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    installPrebidNpm();

    pubads.refresh([slot]);

    expect(recordPrebidRefresh).toHaveBeenCalledTimes(1);
    expect(recordPrebidRefresh).toHaveBeenCalledWith([slot]);
    expect(recordPrebidRefresh.mock.invocationCallOrder[0]).toBeLessThan(
      originalRefresh.mock.invocationCallOrder[0]
    );
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('records every slot in a mixed SRA refresh before its GPT request', () => {
    const deliverySlot = {
      getSlotElementId: () => 'example-mixed-delivery-marker',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const independentSlot = {
      getSlotElementId: () => 'example-mixed-independent-marker',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const targetSlots = [deliverySlot, independentSlot];
    const recordPrebidRefresh = installPrebidRefreshDiagnostics();
    const { originalRefresh, pubads } = installGpt(targetSlots);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        {
          code: 'example-mixed-delivery-marker',
          bids: [{ bidder: 'exampleServer', params: {} }],
        },
      ],
      bidsBackHandler: () => pubads.refresh(targetSlots),
    } as unknown as RequestBidsArg);

    expect(recordPrebidRefresh).toHaveBeenCalledTimes(1);
    expect(recordPrebidRefresh).toHaveBeenCalledWith(targetSlots);
    expect(recordPrebidRefresh.mock.calls[0][0][0]).toBe(deliverySlot);
    expect(recordPrebidRefresh.mock.calls[0][0][1]).toBe(independentSlot);
    expect(recordPrebidRefresh.mock.invocationCallOrder[0]).toBeLessThan(
      originalRefresh.mock.invocationCallOrder[0]
    );
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith(targetSlots, undefined);
  });

  it('records one synthetic timeout fallback before one GPT request', () => {
    vi.useFakeTimers();
    try {
      const slot = {
        getSlotElementId: () => 'example-timeout-marker',
        getTargeting: () => [],
        clearTargeting: vi.fn(),
      };
      const recordPrebidRefresh = installPrebidRefreshDiagnostics();
      const { originalRefresh, pubads } = installGpt([slot]);
      mockRequestBids.mockImplementation(() => undefined);
      installPrebidNpm();

      pubads.refresh([slot]);
      expect(recordPrebidRefresh).not.toHaveBeenCalled();
      expect(originalRefresh).not.toHaveBeenCalled();

      vi.advanceTimersByTime(640);

      expect(recordPrebidRefresh).toHaveBeenCalledTimes(1);
      expect(recordPrebidRefresh).toHaveBeenCalledWith([slot]);
      expect(recordPrebidRefresh.mock.invocationCallOrder[0]).toBeLessThan(
        originalRefresh.mock.invocationCallOrder[0]
      );
      expect(originalRefresh).toHaveBeenCalledTimes(1);
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });

  it('records a caught synthetic auction failure before one GPT fallback request', () => {
    const slot = {
      getSlotElementId: () => 'example-failure-marker',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const recordPrebidRefresh = installPrebidRefreshDiagnostics();
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation(() => {
      throw new Error('example auction failure');
    });
    installPrebidNpm();

    pubads.refresh([slot]);

    expect(recordPrebidRefresh).toHaveBeenCalledTimes(1);
    expect(recordPrebidRefresh).toHaveBeenCalledWith([slot]);
    expect(recordPrebidRefresh.mock.invocationCallOrder[0]).toBeLessThan(
      originalRefresh.mock.invocationCallOrder[0]
    );
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('does not record or refresh again for a late callback after timeout', () => {
    vi.useFakeTimers();
    try {
      const slot = {
        getSlotElementId: () => 'example-late-marker',
        getTargeting: () => [],
        clearTargeting: vi.fn(),
      };
      const recordPrebidRefresh = installPrebidRefreshDiagnostics();
      const { originalRefresh, pubads } = installGpt([slot]);
      let bidsBackHandler: (() => void) | undefined;
      mockRequestBids.mockImplementation((opts) => {
        bidsBackHandler = opts.bidsBackHandler;
      });
      installPrebidNpm();

      pubads.refresh([slot]);
      vi.advanceTimersByTime(640);
      bidsBackHandler?.();

      expect(recordPrebidRefresh).toHaveBeenCalledTimes(1);
      expect(recordPrebidRefresh).toHaveBeenCalledWith([slot]);
      expect(recordPrebidRefresh.mock.invocationCallOrder[0]).toBeLessThan(
        originalRefresh.mock.invocationCallOrder[0]
      );
      expect(originalRefresh).toHaveBeenCalledTimes(1);
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });

  it('does not record an adInit refresh bypass', () => {
    const slot = {
      getSlotElementId: () => 'example-adinit-marker-bypass',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const recordPrebidRefresh = vi.fn();
    testWindow.tsjs = {
      adInitRefreshInProgress: true,
      gptDiagnosticsRecorder: { recordPrebidRefresh },
    };
    const { originalRefresh, pubads } = installGpt([slot]);

    pubads.refresh([slot]);

    expect(recordPrebidRefresh).not.toHaveBeenCalled();
    expect(mockRequestBids).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('does not record empty or invalid refresh passthroughs', () => {
    const slot = {
      getSlotElementId: () => 'example-invalid-marker-bypass',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const recordPrebidRefresh = installPrebidRefreshDiagnostics();
    const { originalRefresh, pubads } = installGpt([slot]);
    const invalidSlots = [slot, null];

    pubads.refresh([]);
    pubads.refresh(invalidSlots);

    expect(recordPrebidRefresh).not.toHaveBeenCalled();
    expect(mockRequestBids).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(2);
    expect(originalRefresh).toHaveBeenNthCalledWith(1, [], undefined);
    expect(originalRefresh).toHaveBeenNthCalledWith(2, invalidSlots, undefined);
  });

  it('does not record a bare refresh when GPT cannot resolve its slot list', () => {
    const recordPrebidRefresh = installPrebidRefreshDiagnostics();
    const originalRefresh = vi.fn();
    const pubads = { refresh: originalRefresh };
    testWindow.googletag = {
      cmd: { push: (fn: () => void) => fn() },
      pubads: () => pubads,
    };
    installRefreshHandler(640);

    pubads.refresh();

    expect(recordPrebidRefresh).not.toHaveBeenCalled();
    expect(mockRequestBids).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith(undefined, undefined);
  });

  it('does not record while a synthetic refresh is still waiting for its auction', () => {
    vi.useFakeTimers();
    try {
      const slot = {
        getSlotElementId: () => 'example-waiting-marker',
        getTargeting: () => [],
        clearTargeting: vi.fn(),
      };
      const recordPrebidRefresh = installPrebidRefreshDiagnostics();
      const { originalRefresh, pubads } = installGpt([slot]);
      let bidsBackHandler: (() => void) | undefined;
      mockRequestBids.mockImplementation((opts) => {
        bidsBackHandler = opts.bidsBackHandler;
      });
      installPrebidNpm();

      pubads.refresh([slot]);

      expect(recordPrebidRefresh).not.toHaveBeenCalled();
      expect(originalRefresh).not.toHaveBeenCalled();

      bidsBackHandler?.();
      expect(recordPrebidRefresh).toHaveBeenCalledTimes(1);
      expect(recordPrebidRefresh.mock.invocationCallOrder[0]).toBeLessThan(
        originalRefresh.mock.invocationCallOrder[0]
      );
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });

  it('still refreshes with unchanged arguments when diagnostics throws', () => {
    const slot = {
      getSlotElementId: () => 'example-throwing-marker',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const refreshOptions = { changeCorrelator: false };
    const recordPrebidRefresh = installPrebidRefreshDiagnostics(() => {
      throw new Error('example diagnostics failure');
    });
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    installPrebidNpm();

    pubads.refresh([slot], refreshOptions);

    expect(recordPrebidRefresh).toHaveBeenCalledTimes(1);
    expect(recordPrebidRefresh).toHaveBeenCalledWith([slot]);
    expect(recordPrebidRefresh.mock.invocationCallOrder[0]).toBeLessThan(
      originalRefresh.mock.invocationCallOrder[0]
    );
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], refreshOptions);
  });

  it('recovers inline params, ordered client bids, and zone when pbjs.adUnits is empty', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['exampleBrowser'],
      serverSideBidders: ['exampleServer', 'appnexus'],
    };
    const runtimeInstance = 'example-runtime-instance';
    const code = `example-slot-${runtimeInstance}`;
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [{ getWidth: () => 320, getHeight: () => 100 }],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const pbjs = installPrebidNpm();
    const firstParams = { placement: 'first' };
    const effectiveParams = { placement: 'effective' };

    pbjs.requestBids({
      adUnits: [
        {
          code,
          mediaTypes: { banner: { name: 'example-zone', sizes: [[320, 100]] } },
          bids: [
            { bidder: 'exampleServer', params: firstParams },
            { bidder: 'exampleBrowser', params: { placement: 'browser-one' } },
            { bidder: 'exampleServer', params: effectiveParams },
            { bidder: 'exampleBrowser', params: { placement: 'browser-two' } },
          ],
        },
      ],
    } as unknown as RequestBidsArg);
    effectiveParams.placement = 'changed-after-auction';

    pubads.refresh([slot]);

    expect(mockPbjs.adUnits).toEqual([]);
    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(refreshAdUnitFromLastRequest()).toEqual({
      code,
      mediaTypes: { banner: { name: 'example-zone', sizes: [[320, 100]] } },
      bids: [
        {
          bidder: 'trustedServer',
          params: {
            storedRequest: false,
            bidderParams: { exampleServer: { placement: 'effective' } },
            zone: 'example-zone',
          },
        },
        { bidder: 'exampleBrowser', params: { placement: 'browser-one' } },
        { bidder: 'exampleBrowser', params: { placement: 'browser-two' } },
      ],
    });
  });

  it('preserves unowned browser bidders in snapshot-backed refreshes', () => {
    testWindow.__tsjs_prebid = { serverSideBidders: ['exampleServer'] };
    const code = 'example-unowned-browser-bidder-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        {
          code,
          bids: [
            { bidder: 'exampleServer', params: { placement: 'server' } },
            { bidder: 'publisherBrowserBidder', params: { placement: 'browser' } },
          ],
        },
      ],
    } as unknown as RequestBidsArg);

    pubads.refresh([slot]);

    expect(mockPbjs.adUnits).toEqual([]);
    expect(refreshAdUnitFromLastRequest().bids).toEqual([
      {
        bidder: 'trustedServer',
        params: { storedRequest: false, bidderParams: { exampleServer: { placement: 'server' } } },
      },
      { bidder: 'publisherBrowserBidder', params: { placement: 'browser' } },
    ]);
  });

  it('isolates nested bidder-param objects and arrays from later publisher mutation', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['exampleBrowser'],
      serverSideBidders: ['exampleServer', 'appnexus'],
    };
    const code = 'example-nested-params-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const pbjs = installPrebidNpm();
    const serverParams = {
      placement: {
        rules: [{ label: 'original-rule' }],
        sizes: [300, 250],
      },
    };
    const browserParams = {
      groups: [{ values: ['original-value'] }],
    };

    pbjs.requestBids({
      adUnits: [
        {
          code,
          bids: [
            { bidder: 'exampleServer', params: serverParams },
            { bidder: 'exampleBrowser', params: browserParams },
          ],
        },
      ],
    } as unknown as RequestBidsArg);
    serverParams.placement.rules[0].label = 'changed-rule';
    serverParams.placement.sizes.push(999);
    browserParams.groups[0].values[0] = 'changed-value';

    pubads.refresh([slot]);

    const expectedBids = [
      {
        bidder: 'trustedServer',
        params: {
          storedRequest: false,
          bidderParams: {
            exampleServer: {
              placement: {
                rules: [{ label: 'original-rule' }],
                sizes: [300, 250],
              },
            },
          },
        },
      },
      {
        bidder: 'exampleBrowser',
        params: { groups: [{ values: ['original-value'] }] },
      },
    ];
    const firstRefreshBids = refreshAdUnitFromLastRequest().bids;
    expect(firstRefreshBids).toEqual(expectedBids);

    firstRefreshBids[0].params.bidderParams.exampleServer.placement.rules[0].label =
      'changed-refresh-rule';
    firstRefreshBids[0].params.bidderParams.exampleServer.placement.sizes.push(777);
    firstRefreshBids[1].params.groups[0].values[0] = 'changed-refresh-value';
    pubads.refresh([slot]);

    expect(refreshAdUnitFromLastRequest().bids).toEqual(expectedBids);
  });

  it('keeps snapshots across repeated synthetic refreshes and overwrites newer publisher config', () => {
    const code = 'example-dynamic-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        {
          code,
          mediaTypes: { banner: { name: 'example-zone-one', sizes: [[300, 250]] } },
          bids: [{ bidder: 'exampleServer', params: { placement: 'one' } }],
        },
      ],
    } as unknown as RequestBidsArg);
    pubads.refresh([slot]);
    expect(refreshAdUnitFromLastRequest().bids[0].params).toEqual({
      storedRequest: false,
      bidderParams: { exampleServer: { placement: 'one' } },
      zone: 'example-zone-one',
    });

    pubads.refresh([slot]);
    expect(refreshAdUnitFromLastRequest().bids[0].params).toEqual({
      storedRequest: false,
      bidderParams: { exampleServer: { placement: 'one' } },
      zone: 'example-zone-one',
    });

    pbjs.requestBids({
      adUnits: [
        {
          code,
          mediaTypes: { banner: { name: 'example-zone-two', sizes: [[300, 250]] } },
          bids: [{ bidder: 'exampleServer', params: { placement: 'two' } }],
        },
      ],
    } as unknown as RequestBidsArg);
    pubads.refresh([slot]);

    expect(refreshAdUnitFromLastRequest().bids[0].params).toEqual({
      storedRequest: false,
      bidderParams: { exampleServer: { placement: 'two' } },
      zone: 'example-zone-two',
    });
  });

  it('does not cross-contaminate dynamic-code snapshots and retains the global fallback', () => {
    const slotOne = {
      getSlotElementId: () => 'example-code-one',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const slotTwo = {
      getSlotElementId: () => 'example-code-two',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const globalSlot = {
      getSlotElementId: () => 'example-global-code',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slotOne, slotTwo, globalSlot]);
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        {
          code: 'example-code-one',
          bids: [{ bidder: 'exampleServer', params: { placement: 'one' } }],
        },
        {
          code: 'example-code-two',
          bids: [{ bidder: 'exampleServer', params: { placement: 'two' } }],
        },
      ],
    } as unknown as RequestBidsArg);
    mockPbjs.adUnits = [
      {
        code: 'example-global-code',
        bids: [{ bidder: 'exampleFallback', params: { placement: 'global' } }],
      },
    ];

    pubads.refresh([slotOne]);
    expect(refreshAdUnitFromLastRequest().bids[0].params.bidderParams).toEqual({
      exampleServer: { placement: 'one' },
    });
    pubads.refresh([slotTwo]);
    expect(refreshAdUnitFromLastRequest().bids[0].params.bidderParams).toEqual({
      exampleServer: { placement: 'two' },
    });
    pubads.refresh([globalSlot]);
    expect(refreshAdUnitFromLastRequest().bids[0].params.bidderParams).toEqual({
      exampleFallback: { placement: 'global' },
    });
  });

  it('prefers a rich live unit when a fresh same-code request overwrites the snapshot with empty bids', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['exampleBrowser'],
      serverSideBidders: ['exampleServer', 'appnexus'],
    };
    const code = 'example-live-rich-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const liveUnit = {
      code,
      bids: [
        { bidder: 'exampleServer', params: { placement: 'live-server' } },
        { bidder: 'exampleBrowser', params: { placement: 'live-browser' } },
      ],
    };
    mockPbjs.adUnits = [liveUnit];
    const pbjs = installPrebidNpm();

    pbjs.requestBids();
    pbjs.requestBids({ adUnits: [{ code, bids: [] }] } as unknown as RequestBidsArg);
    pubads.refresh([slot]);

    expect(refreshAdUnitFromLastRequest().bids).toEqual([
      {
        bidder: 'trustedServer',
        params: {
          storedRequest: false,
          bidderParams: { exampleServer: { placement: 'live-server' } },
        },
      },
      { bidder: 'exampleBrowser', params: { placement: 'live-browser' } },
    ]);
  });

  it('filters unowned stored bidder params before snapshot, reuse, and refresh recovery', () => {
    testWindow.__tsjs_prebid = { serverSideBidders: ['exampleServer'] };
    const code = 'example-stored-envelope-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const pbjs = installPrebidNpm();
    const adUnits = [
      {
        code,
        bids: [
          {
            bidder: 'trustedServer',
            params: {
              bidderParams: {
                exampleServer: { placement: 'authoritative' },
                pbsProviderId: { placement: 'provider' },
                returnedSeatAlias: { placement: 'alias' },
              },
            },
          },
        ],
      },
    ];

    pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);
    expect(adUnits[0].bids[0].params?.bidderParams).toEqual({
      exampleServer: { placement: 'authoritative' },
    });

    pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);
    expect(adUnits[0].bids[0].params?.bidderParams).toEqual({
      exampleServer: { placement: 'authoritative' },
    });

    pubads.refresh([slot]);
    expect(refreshAdUnitFromLastRequest().bids[0].params?.bidderParams).toEqual({
      exampleServer: { placement: 'authoritative' },
    });
  });

  it('does not resurrect an older snapshot when the live unit is intentionally empty', () => {
    const code = 'example-live-empty-slot';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([slot]);
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: { placement: 'snapshot' } }] }],
    } as unknown as RequestBidsArg);
    mockPbjs.adUnits = [{ code, bids: [] }];
    pubads.refresh([slot]);

    expect(refreshAdUnitFromLastRequest().bids).toEqual([
      { bidder: 'trustedServer', params: { storedRequest: false, bidderParams: {} } },
    ]);
  });

  it('evicts snapshots with the matching removeAdUnit lifecycle', () => {
    const codes = ['example-remove-one', 'example-remove-two', 'example-remove-all'];
    const slots = codes.map((code) => ({
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    }));
    const { pubads } = installGpt(slots);
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: codes.map((code) => ({
        code,
        bids: [{ bidder: 'exampleServer', params: { placement: code } }],
      })),
    } as unknown as RequestBidsArg);
    (pbjs as unknown as { removeAdUnit: (adUnitCode?: string | string[]) => void }).removeAdUnit(
      codes[0]
    );
    (pbjs as unknown as { removeAdUnit: (adUnitCode?: string | string[]) => void }).removeAdUnit([
      codes[1],
    ]);

    pubads.refresh([slots[0]]);
    expect(refreshAdUnitFromLastRequest().bids[0].params).toEqual({
      storedRequest: false,
      bidderParams: {},
    });
    pubads.refresh([slots[1]]);
    expect(refreshAdUnitFromLastRequest().bids[0].params).toEqual({
      storedRequest: false,
      bidderParams: {},
    });
    pubads.refresh([slots[2]]);
    expect(refreshAdUnitFromLastRequest().bids[0].params.bidderParams).toEqual({
      exampleServer: { placement: codes[2] },
    });

    (pbjs as unknown as { removeAdUnit: (adUnitCode?: string | string[]) => void }).removeAdUnit();
    pubads.refresh([slots[2]]);
    expect(refreshAdUnitFromLastRequest().bids[0].params).toEqual({
      storedRequest: false,
      bidderParams: {},
    });
  });

  it('bounds snapshots with LRU eviction while retaining a recently refreshed entry', () => {
    const capacity = 256;
    const oldestCode = 'example-lru-0';
    const activeCode = `example-lru-${capacity - 1}`;
    const oldestSlot = {
      getSlotElementId: () => oldestCode,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const activeSlot = {
      getSlotElementId: () => activeCode,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { pubads } = installGpt([oldestSlot, activeSlot]);
    const pbjs = installPrebidNpm();

    for (let index = 0; index < capacity; index += 1) {
      pbjs.requestBids({
        adUnits: [
          {
            code: `example-lru-${index}`,
            bids: [{ bidder: 'exampleServer', params: { placement: index } }],
          },
        ],
      } as unknown as RequestBidsArg);
    }

    pubads.refresh([activeSlot]);
    pbjs.requestBids({
      adUnits: [
        {
          code: `example-lru-${capacity}`,
          bids: [{ bidder: 'exampleServer', params: { placement: capacity } }],
        },
      ],
    } as unknown as RequestBidsArg);

    pubads.refresh([oldestSlot]);
    expect(refreshAdUnitFromLastRequest().bids[0].params).toEqual({
      storedRequest: false,
      bidderParams: {},
    });
    pubads.refresh([activeSlot]);
    expect(refreshAdUnitFromLastRequest().bids[0].params.bidderParams).toEqual({
      exampleServer: { placement: capacity - 1 },
    });
  });

  it('bypasses explicit covered subset delivery refreshes without clearing targeting', () => {
    const slotOne = {
      getSlotElementId: () => 'example-covered-one',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const slotTwo = {
      getSlotElementId: () => 'example-covered-two-container',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    testWindow.tsjs = {
      adSlots: [{ div_id: 'example-covered-two', formats: [[300, 250]], targeting: {} }],
    };
    const { originalRefresh, pubads } = installGpt([slotOne, slotTwo]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        { code: 'example-covered-one', bids: [{ bidder: 'exampleServer', params: {} }] },
        { code: 'example-covered-two', bids: [{ bidder: 'exampleServer', params: {} }] },
      ],
      bidsBackHandler: () => {
        pubads.refresh([slotOne]);
        pubads.refresh([slotTwo]);
      },
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slotOne.clearTargeting).not.toHaveBeenCalled();
    expect(slotTwo.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(2);
    expect(originalRefresh).toHaveBeenNthCalledWith(1, [slotOne], undefined);
    expect(originalRefresh).toHaveBeenNthCalledWith(2, [slotTwo], undefined);
  });

  it('registers delivery state for a publisher auction without a bidsBackHandler', () => {
    const code = 'example-handlerless-delivery';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
    } as unknown as RequestBidsArg);
    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('preserves one mixed refresh request and its original options', () => {
    const deliverySlot = {
      getSlotElementId: () => 'example-sra-delivery',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const independentSlot = {
      getSlotElementId: () => 'example-sra-independent',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const refreshOptions = { changeCorrelator: true };
    const { originalRefresh, pubads } = installGpt([deliverySlot, independentSlot]);
    let syntheticBidsBackHandler: (() => void) | undefined;
    mockRequestBids.mockImplementation((opts) => {
      if (mockRequestBids.mock.calls.length === 1) {
        completePublisherAuction(opts);
      } else {
        syntheticBidsBackHandler = opts.bidsBackHandler;
      }
    });
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code: 'example-sra-delivery', bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => pubads.refresh([deliverySlot, independentSlot], refreshOptions),
    } as unknown as RequestBidsArg);

    expect(originalRefresh).not.toHaveBeenCalled();
    expect(independentSlot.clearTargeting).toHaveBeenCalledWith('hb_adid');

    syntheticBidsBackHandler?.();

    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([deliverySlot, independentSlot], refreshOptions);
  });

  it('partitions a bare delivery refresh from an unmatched GPT slot', () => {
    const coveredSlot = {
      getSlotElementId: () => 'example-covered',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const gamOnlySlot = {
      getSlotElementId: () => 'example-gam-only-interstitial',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([coveredSlot, gamOnlySlot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code: 'example-covered', bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => pubads.refresh(),
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(coveredSlot.clearTargeting).not.toHaveBeenCalled();
    expect(gamOnlySlot.clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([coveredSlot, gamOnlySlot], undefined);
  });

  it('keeps explicit unrelated lists synthetic and partitions mixed delivery lists', () => {
    const coveredSlot = {
      getSlotElementId: () => 'example-covered',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const unrelatedSlot = {
      getSlotElementId: () => 'example-unrelated',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([coveredSlot, unrelatedSlot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code: 'example-covered', bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => {
        pubads.refresh([unrelatedSlot]);
        pubads.refresh([coveredSlot, unrelatedSlot]);
      },
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(3);
    expect(
      mockRequestBids.mock.calls[1][0].adUnits.map((unit: { code?: string }) => unit.code)
    ).toEqual(['example-unrelated']);
    expect(
      mockRequestBids.mock.calls[2][0].adUnits.map((unit: { code?: string }) => unit.code)
    ).toEqual(['example-unrelated']);
    expect(coveredSlot.clearTargeting).not.toHaveBeenCalled();
    expect(unrelatedSlot.clearTargeting).toHaveBeenCalledWith('ts_initial');
    expect(unrelatedSlot.clearTargeting).toHaveBeenCalledWith('hb_cache_path');
    expect(originalRefresh).toHaveBeenCalledTimes(2);
    expect(originalRefresh).toHaveBeenNthCalledWith(1, [unrelatedSlot], undefined);
    expect(originalRefresh).toHaveBeenNthCalledWith(2, [coveredSlot, unrelatedSlot], undefined);
  });

  it('partitions four delivered slots from an unmatched explicit slot', () => {
    const coveredSlots = Array.from({ length: 4 }, (_, index) => ({
      getSlotElementId: () => `example-covered-${index}`,
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    }));
    const gamOnlySlot = {
      getSlotElementId: () => 'example-gam-only-interstitial',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const refreshSlots = [...coveredSlots, gamOnlySlot];
    const { originalRefresh, pubads } = installGpt(refreshSlots);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: coveredSlots.map((_, index) => ({
        code: `example-covered-${index}`,
        bids: [{ bidder: 'exampleServer', params: { placement: index } }],
      })),
      bidsBackHandler: () => pubads.refresh(refreshSlots),
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    coveredSlots.forEach((slot) => expect(slot.clearTargeting).not.toHaveBeenCalled());
    expect(gamOnlySlot.clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith(refreshSlots, undefined);
  });

  it('expires an unconsumed publisher delivery before a later refresh', () => {
    vi.useFakeTimers();
    try {
      const code = 'example-expired-delivery';
      const slot = {
        getSlotElementId: () => code,
        getTargeting: () => [],
        getSizes: () => [[300, 250]],
        clearTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      mockRequestBids.mockImplementation((opts) =>
        completePublisherAuction(opts, { applyTargeting: false })
      );
      const pbjs = installPrebidNpm();

      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      } as unknown as RequestBidsArg);
      vi.advanceTimersByTime(5001);
      pubads.refresh([slot]);

      expect(mockRequestBids).toHaveBeenCalledTimes(2);
      expect(slot.clearTargeting).toHaveBeenCalledWith('hb_adid');
      expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });

  it('expires an unconsumed targeted delivery before a later refresh', () => {
    vi.useFakeTimers();
    try {
      const code = 'example-expired-targeted-delivery';
      const slot = {
        getSlotElementId: () => code,
        getTargeting: () => [],
        getSizes: () => [[300, 250]],
        clearTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
      const pbjs = installPrebidNpm();

      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      } as unknown as RequestBidsArg);
      vi.advanceTimersByTime(5001);
      pubads.refresh([slot]);

      expect(mockRequestBids).toHaveBeenCalledTimes(2);
      expect(slot.clearTargeting).toHaveBeenCalledWith('hb_adid');
      expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });

  it('correlates a targeted delivery refresh after more than one second without a timer race', () => {
    vi.useFakeTimers();
    try {
      const code = 'example-delayed-delivery';
      const auctionId = 'example-delayed-auction';
      const slot = {
        getSlotElementId: () => code,
        getTargeting: () => [],
        getSizes: () => [[300, 250]],
        clearTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      mockRequestBids.mockImplementation((opts) =>
        completePublisherAuction(opts, { auctionId, applyTargeting: false })
      );
      const pbjs = installPrebidNpm();

      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => {
          setTimeout(() => {
            deliveryAdIds.set(slot, `${auctionId}-${code}`);
            pubads.refresh([slot]);
          }, 1500);
        },
      } as unknown as RequestBidsArg);

      vi.advanceTimersByTime(1500);

      expect(mockRequestBids).toHaveBeenCalledTimes(1);
      expect(slot.clearTargeting).not.toHaveBeenCalled();
      expect(originalRefresh).toHaveBeenCalledTimes(1);
      expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);

      pubads.refresh([slot]);
      expect(mockRequestBids).toHaveBeenCalledTimes(2);
      expect(slot.clearTargeting).toHaveBeenCalledWith('hb_adid');
      expect(originalRefresh).toHaveBeenCalledTimes(2);
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });

  it('correlates a publisher code through the default GPT ad-unit path', () => {
    const code = '/123/homepage_leaderboard';
    const elementId = 'div-gpt-ad-leaderboard';
    const slot = {
      getSlotElementId: () => elementId,
      getAdUnitPath: () => code,
      getTargeting: () => [],
      getSizes: () => [[728, 90]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    let publisherAuction: Parameters<typeof completePublisherAuction>[0];
    mockRequestBids.mockImplementation((options) => {
      publisherAuction = options;
    });
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => pubads.refresh([slot]),
    } as unknown as RequestBidsArg);

    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    expect(
      claimFirstImpressionForTrustedServer(ts, document.getElementById(elementId)!)
    ).toBeUndefined();

    publisherAuction!.bidsBackHandler?.({}, false, 'example-path-auction');

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledOnce();
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('keeps an exact publisher delivery after its prefix-resolved element loses visibility', () => {
    const code = 'example-responsive-';
    const elementId = 'example-responsive-leaderboard';
    const adId = 'example-responsive-ad-id';
    const slot = {
      getSlotElementId: () => elementId,
      getTargeting: () => [],
      getSizes: () => [[728, 90]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((options) => {
      options.bidsBackHandler?.({
        [code]: { bids: [{ adId, adUnitCode: code }] },
      });
    });
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => {
        document.getElementById(elementId)!.style.display = 'none';
        deliveryAdIds.set(slot, adId);
        pubads.refresh([slot]);
      },
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledOnce();
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('correlates null and no-argument targeting with a custom GPT slot match', () => {
    const code = 'example-custom-matched-code';
    const slot = {
      getSlotElementId: () => 'example-different-gpt-slot',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const publisherElement = document.createElement('div');
    publisherElement.id = code;
    publisherElement.appendChild(document.getElementById('example-different-gpt-slot')!);
    document.body.appendChild(publisherElement);
    let auctionId = 'example-null-auction';
    const setTargetingForGPTAsync = vi.fn(() => {
      deliveryAdIds.set(slot, `${auctionId}-${code}`);
    });
    mockPbjs.setTargetingForGPTAsync = setTargetingForGPTAsync;
    mockRequestBids.mockImplementation((opts) =>
      completePublisherAuction(opts, { auctionId, applyTargeting: false })
    );
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => {
        (
          pbjs as unknown as { setTargetingForGPTAsync: (codes?: string[]) => void }
        ).setTargetingForGPTAsync(null, () => () => true);
        pubads.refresh([slot]);
      },
    } as unknown as RequestBidsArg);

    auctionId = 'example-no-argument-auction';
    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => {
        (
          pbjs as unknown as { setTargetingForGPTAsync: (codes?: string[]) => void }
        ).setTargetingForGPTAsync();
        pubads.refresh([slot]);
      },
    } as unknown as RequestBidsArg);

    expect(setTargetingForGPTAsync).toHaveBeenNthCalledWith(1, null, expect.any(Function));
    expect(setTargetingForGPTAsync).toHaveBeenNthCalledWith(2);
    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenNthCalledWith(1, [slot], undefined);
    expect(originalRefresh).toHaveBeenNthCalledWith(2, [slot], undefined);
    mockPbjs.setTargetingForGPTAsync = undefined;
  });

  it('correlates requested no-bid slots without manufacturing unrelated bid state', () => {
    const slot = {
      getSlotElementId: () => 'example-no-bid-delivery',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation(
      (opts?: { bidsBackHandler?: (...args: unknown[]) => void }) => {
        opts?.bidsBackHandler?.({ 'example-no-bid-delivery': { bids: [null, {}] } }, false, 'bad');
      }
    );
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        { code: 'example-no-bid-delivery', bids: [{ bidder: 'exampleServer', params: {} }] },
      ],
      bidsBackHandler: () => pubads.refresh([slot]),
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('bounds code-only delivery correlation to one suppressed independent refresh', () => {
    const code = 'example-code-only-delivery';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) =>
      completePublisherAuction(opts, { applyTargeting: false })
    );
    const pbjs = installPrebidNpm();

    // Model an initial impression rendered with display() after an auction
    // that did not apply hb_adid targeting. Its code-only state is unconsumed.
    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
    } as unknown as RequestBidsArg);

    pubads.refresh([slot]);
    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(1);

    pubads.refresh([slot]);
    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(slot.clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(originalRefresh).toHaveBeenCalledTimes(2);
  });

  it('does not use code fallback when a slot has an unmatched hb_adid', () => {
    const code = 'example-stale-targeting';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: (key: string) => (key === 'hb_adid' ? ['example-stale-ad-id'] : []),
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) =>
      completePublisherAuction(opts, { applyTargeting: false })
    );
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => pubads.refresh([slot]),
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(slot.clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('uses an independent auction when a pending hb_adid exceeds the capacity bound', () => {
    const capacity = 2048;
    const code = 'example-capacity-delivery';
    const oldestAdId = 'example-capacity-ad-0';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => {
      if (mockRequestBids.mock.calls.length === 1) {
        opts.bidsBackHandler?.({
          [code]: {
            bids: Array.from({ length: capacity + 1 }, (_, index) => ({
              adId: `example-capacity-ad-${index}`,
              adUnitCode: code,
            })),
          },
        });
        return;
      }
      completePublisherAuction(opts);
    });
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
    } as unknown as RequestBidsArg);
    deliveryAdIds.set(slot, oldestAdId);
    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(slot.clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('bypasses a mixed explicit delivery list spanning nested contexts', () => {
    const outerSlot = {
      getSlotElementId: () => 'example-outer-delivery',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const innerSlot = {
      getSlotElementId: () => 'example-inner-delivery',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const gamOnlySlot = {
      getSlotElementId: () => 'example-gam-only-interstitial',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const refreshSlots = [innerSlot, outerSlot, gamOnlySlot];
    const { originalRefresh, pubads } = installGpt(refreshSlots);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        { code: 'example-outer-delivery', bids: [{ bidder: 'exampleServer', params: {} }] },
      ],
      bidsBackHandler: () => {
        pbjs.requestBids({
          adUnits: [
            { code: 'example-inner-delivery', bids: [{ bidder: 'exampleServer', params: {} }] },
          ],
          bidsBackHandler: () => pubads.refresh(refreshSlots),
        } as unknown as RequestBidsArg);
      },
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(3);
    expect(innerSlot.clearTargeting).not.toHaveBeenCalled();
    expect(outerSlot.clearTargeting).not.toHaveBeenCalled();
    expect(gamOnlySlot.clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith(refreshSlots, undefined);
  });

  it('correlates a microtask refresh by its requested code without targeting', async () => {
    const slot = {
      getSlotElementId: () => 'example-deferred-refresh',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) =>
      completePublisherAuction(opts, { applyTargeting: false })
    );
    const pbjs = installPrebidNpm();
    let deferredRefresh: Promise<void> | undefined;

    pbjs.requestBids({
      adUnits: [
        { code: 'example-deferred-refresh', bids: [{ bidder: 'exampleServer', params: {} }] },
      ],
      bidsBackHandler: () => {
        deferredRefresh = Promise.resolve().then(() => pubads.refresh([slot]));
      },
    } as unknown as RequestBidsArg);
    await deferredRefresh;

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('correlates targeting and refresh deferred together to a microtask', async () => {
    const code = 'example-targeted-microtask';
    const auctionId = 'example-targeted-microtask-auction';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) =>
      completePublisherAuction(opts, { auctionId, applyTargeting: false })
    );
    const pbjs = installPrebidNpm();
    let deferredRefresh: Promise<void> | undefined;

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => {
        deferredRefresh = Promise.resolve().then(() => {
          deliveryAdIds.set(slot, `${auctionId}-${code}`);
          pubads.refresh([slot]);
        });
      },
    } as unknown as RequestBidsArg);
    await deferredRefresh;

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('preserves a sibling registration after consuming an exact overlapping delivery', () => {
    const code = 'example-overlapping-code';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    for (let index = 0; index < 2; index += 1) {
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => {},
      } as unknown as RequestBidsArg);
    }

    deliveryAdIds.set(slot, `example-auction-0-${code}`);
    pubads.refresh([slot]);
    deliveryAdIds.set(slot, `example-auction-1-${code}`);
    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenNthCalledWith(1, [slot], undefined);
    expect(originalRefresh).toHaveBeenNthCalledWith(2, [slot], undefined);
  });

  it('uses the active callback registration for overlapping code-only deliveries', () => {
    const code = 'example-active-overlapping-code';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const auctions: Array<Parameters<typeof completePublisherAuction>[0]> = [];
    mockRequestBids.mockImplementation((options) => {
      auctions.push(options);
    });
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () => {
        pbjs.requestBids({
          adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
          bidsBackHandler: () => pubads.refresh([slot]),
        } as unknown as RequestBidsArg);
        auctions[1]!.bidsBackHandler?.({}, false, 'example-inner-auction');
        pubads.refresh([slot]);
      },
    } as unknown as RequestBidsArg);

    auctions[0]!.bidsBackHandler?.({}, false, 'example-outer-auction');

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(2);
    expect(originalRefresh).toHaveBeenNthCalledWith(1, [slot], undefined);
    expect(originalRefresh).toHaveBeenNthCalledWith(2, [slot], undefined);
  });

  it('does not guess between ordinary overlapping code-only registrations', () => {
    const code = 'example-ambiguous-code-only';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    for (let index = 0; index < 2; index += 1) {
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => {},
      } as unknown as RequestBidsArg);
    }

    deliveryAdIds.delete(slot);
    pubads.refresh([slot]);
    expect(mockRequestBids).toHaveBeenCalledTimes(3);

    deliveryAdIds.set(slot, `example-auction-0-${code}`);
    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(3);
    expect(originalRefresh).toHaveBeenCalledTimes(2);
  });

  it('fails closed without consuming TS-owned ambiguous code-only registrations', () => {
    const code = 'example-ts-ambiguous-code-only';
    const element = document.createElement('div');
    element.id = code;
    document.body.appendChild(element);
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
      setTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const ts = (testWindow.tsjs ??= {}) as unknown as TsjsApi;
    claimFirstImpressionForTrustedServer(ts, element);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    for (let index = 0; index < 2; index += 1) {
      pbjs.requestBids({
        adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
        bidsBackHandler: () => {},
      } as unknown as RequestBidsArg);
    }

    deliveryAdIds.delete(slot);
    pubads.refresh([slot]);
    deliveryAdIds.set(slot, `example-auction-0-${code}`);
    pubads.refresh([slot]);
    deliveryAdIds.set(slot, `example-auction-1-${code}`);
    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(originalRefresh).not.toHaveBeenCalled();
    element.remove();
  });

  it('filters invalid explicit entries without duplicating or leaking a valid delivery', () => {
    const code = 'example-valid-delivery';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
      bidsBackHandler: () =>
        pubads.refresh([slot, undefined, null] as unknown as Array<Record<string, unknown>>),
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledWith([slot, undefined, null], undefined);

    pubads.refresh([slot]);
    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(slot.clearTargeting).not.toHaveBeenCalled();
  });

  it('does not mutate reused publisher request options', () => {
    const code = 'example-reused-request';
    const slot = {
      getSlotElementId: () => code,
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();
    const request = {
      adUnits: [{ code, bids: [{ bidder: 'exampleServer', params: {} }] }],
    };

    pbjs.requestBids(request as unknown as RequestBidsArg);
    pbjs.requestBids(request as unknown as RequestBidsArg);
    pubads.refresh([slot]);

    expect(request).not.toHaveProperty('bidsBackHandler');
    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('falls back to one GPT refresh when a synthetic auction throws', () => {
    const slot = {
      getSlotElementId: () => 'example-throwing-refresh',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    const setTargetingForGPTAsync = vi.fn();
    mockPbjs.setTargetingForGPTAsync = setTargetingForGPTAsync;
    mockRequestBids.mockImplementation(() => {
      throw new Error('example synthetic failure');
    });
    installPrebidNpm();

    pubads.refresh([slot]);

    expect(slot.clearTargeting).toHaveBeenCalledWith('hb_adid');
    expect(setTargetingForGPTAsync).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('applies targeting before falling back when a synthetic auction never calls back', () => {
    vi.useFakeTimers();
    try {
      const slot = {
        getSlotElementId: () => 'example-missing-refresh-callback',
        getTargeting: () => [],
        clearTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      const setTargetingForGPTAsync = vi.fn();
      mockPbjs.setTargetingForGPTAsync = setTargetingForGPTAsync;
      mockRequestBids.mockImplementation(() => undefined);
      installPrebidNpm();

      pubads.refresh([slot]);
      expect(originalRefresh).not.toHaveBeenCalled();
      vi.advanceTimersByTime(640);

      expect(setTargetingForGPTAsync).toHaveBeenCalledWith(['example-missing-refresh-callback']);
      expect(setTargetingForGPTAsync.mock.invocationCallOrder[0]).toBeLessThan(
        originalRefresh.mock.invocationCallOrder[0]
      );
      expect(originalRefresh).toHaveBeenCalledTimes(1);
      expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });

  it('applies fallback targeting once and ignores a late synthetic callback', () => {
    vi.useFakeTimers();
    try {
      const slot = {
        getSlotElementId: () => 'example-late-refresh-callback',
        getTargeting: () => [],
        clearTargeting: vi.fn(),
      };
      const { originalRefresh, pubads } = installGpt([slot]);
      const setTargetingForGPTAsync = vi.fn();
      mockPbjs.setTargetingForGPTAsync = setTargetingForGPTAsync;
      let syntheticBidsBackHandler: (() => void) | undefined;
      mockRequestBids.mockImplementation((opts) => {
        syntheticBidsBackHandler = opts.bidsBackHandler;
      });
      installPrebidNpm();

      pubads.refresh([slot]);
      vi.advanceTimersByTime(640);
      syntheticBidsBackHandler?.();

      expect(setTargetingForGPTAsync).toHaveBeenCalledTimes(1);
      expect(setTargetingForGPTAsync).toHaveBeenCalledWith(['example-late-refresh-callback']);
      expect(setTargetingForGPTAsync.mock.invocationCallOrder[0]).toBeLessThan(
        originalRefresh.mock.invocationCallOrder[0]
      );
      expect(originalRefresh).toHaveBeenCalledTimes(1);
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });

  it('completes a synthetic refresh when targeting throws', () => {
    const slot = {
      getSlotElementId: () => 'example-throwing-targeting',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockPbjs.setTargetingForGPTAsync = vi.fn(() => {
      throw new Error('example targeting failure');
    });
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    installPrebidNpm();

    pubads.refresh([slot]);

    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });

  it('does not stack the removeAdUnit lifecycle wrapper across installation', () => {
    const pbjs = installPrebidNpm();
    installPrebidNpm();

    (pbjs as unknown as { removeAdUnit: (adUnitCode?: string | string[]) => void }).removeAdUnit(
      'example-reinstalled-slot'
    );

    expect(mockRemoveAdUnit).toHaveBeenCalledTimes(1);
  });

  it('keeps nested publisher delivery contexts isolated during reentrant auctions', () => {
    const outerSlot = {
      getSlotElementId: () => 'example-outer-delivery',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const innerSlot = {
      getSlotElementId: () => 'example-inner-delivery',
      getTargeting: () => [],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([outerSlot, innerSlot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    const pbjs = installPrebidNpm();

    pbjs.requestBids({
      adUnits: [
        { code: 'example-outer-delivery', bids: [{ bidder: 'exampleServer', params: {} }] },
      ],
      bidsBackHandler: () => {
        pbjs.requestBids({
          adUnits: [
            { code: 'example-inner-delivery', bids: [{ bidder: 'exampleServer', params: {} }] },
          ],
          bidsBackHandler: () => pubads.refresh([innerSlot]),
        } as unknown as RequestBidsArg);
        pubads.refresh([outerSlot]);
      },
    } as unknown as RequestBidsArg);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(innerSlot.clearTargeting).not.toHaveBeenCalled();
    expect(outerSlot.clearTargeting).not.toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenNthCalledWith(1, [innerSlot], undefined);
    expect(originalRefresh).toHaveBeenNthCalledWith(2, [outerSlot], undefined);
  });

  it('cleans delivery context after a publisher callback throws', () => {
    const slot = {
      getSlotElementId: () => 'example-throwing-callback',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) =>
      completePublisherAuction(opts, { applyTargeting: false })
    );
    const pbjs = installPrebidNpm();

    expect(() =>
      pbjs.requestBids({
        adUnits: [
          {
            code: 'example-throwing-callback',
            bids: [{ bidder: 'exampleServer', params: {} }],
          },
        ],
        bidsBackHandler: () => {
          throw new Error('example callback failure');
        },
      } as unknown as RequestBidsArg)
    ).toThrow('example callback failure');

    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(2);
    expect(slot.clearTargeting).toHaveBeenCalled();
    expect(originalRefresh).toHaveBeenCalledTimes(1);
  });

  it('completes an internal synthetic refresh once without recursion', () => {
    const slot = {
      getSlotElementId: () => 'example-independent-refresh',
      getTargeting: () => [],
      getSizes: () => [[300, 250]],
      clearTargeting: vi.fn(),
    };
    const { originalRefresh, pubads } = installGpt([slot]);
    mockRequestBids.mockImplementation((opts) => completePublisherAuction(opts));
    installPrebidNpm();

    pubads.refresh([slot]);

    expect(mockRequestBids).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledTimes(1);
    expect(originalRefresh).toHaveBeenCalledWith([slot], undefined);
  });
});

describe('prebid/client-side bidders', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockPbjs.requestBids = mockRequestBids;
    mockPbjs.adUnits = [];
    mockGetUserIdsAsEids.mockReset();
    mockGetUserIdsAsEids.mockReturnValue([]);
    delete testWindow.__tsjs_prebid;
  });

  afterEach(() => {
    delete testWindow.__tsjs_prebid;
  });

  it('excludes client-side bidders from trustedServer bidderParams', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['rubicon'],
      serverSideBidders: ['appnexus', 'exampleServer', 'kargo'],
    };

    const pbjs = installPrebidNpm();

    const adUnits = [
      {
        bids: [
          { bidder: 'appnexus', params: { placementId: 123 } },
          { bidder: 'rubicon', params: { accountId: 'abc' } },
          { bidder: 'kargo', params: { placementId: 'k1' } },
        ],
      },
    ];
    pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

    const tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
    expect(tsBid).toBeDefined();
    // rubicon should NOT be in bidderParams — it runs client-side
    expect(tsBid.params.bidderParams).toEqual({
      appnexus: { placementId: 123 },
      kargo: { placementId: 'k1' },
    });
  });

  it('preserves client-side bidder bids as standalone entries', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['rubicon'],
      serverSideBidders: ['appnexus', 'exampleServer', 'kargo'],
    };

    const pbjs = installPrebidNpm();

    const adUnits = [
      {
        bids: [
          { bidder: 'appnexus', params: { placementId: 123 } },
          { bidder: 'rubicon', params: { accountId: 'abc' } },
        ],
      },
    ];
    pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

    // rubicon bid should remain untouched as a standalone entry
    const rubiconBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'rubicon') as TestBid;
    expect(rubiconBid).toBeDefined();
    expect(rubiconBid.params).toEqual({ accountId: 'abc' });
    expect(adUnits[0].bids.find((b: TestBid) => b.bidder === 'appnexus')).toBeUndefined();
  });

  it('handles multiple client-side bidders', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['rubicon', 'openx'],
      serverSideBidders: ['appnexus', 'exampleServer'],
    };

    const pbjs = installPrebidNpm();

    const adUnits = [
      {
        bids: [
          { bidder: 'appnexus', params: { placementId: 123 } },
          { bidder: 'rubicon', params: { accountId: 'abc' } },
          { bidder: 'openx', params: { unit: '456' } },
        ],
      },
    ];
    pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

    const tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
    // Only appnexus should be in bidderParams
    expect(tsBid.params.bidderParams).toEqual({
      appnexus: { placementId: 123 },
    });

    // Both client-side bidders should remain
    expect(adUnits[0].bids.find((b: TestBid) => b.bidder === 'rubicon')).toBeDefined();
    expect(adUnits[0].bids.find((b: TestBid) => b.bidder === 'openx')).toBeDefined();
    expect(adUnits[0].bids.find((b: TestBid) => b.bidder === 'appnexus')).toBeUndefined();
  });

  it('leaves all unowned bidders in browser demand when no routes are configured', () => {
    testWindow.__tsjs_prebid = { serverSideBidders: [] };
    const pbjs = installPrebidNpm();

    const adUnits = [
      {
        bids: [
          { bidder: 'appnexus', params: { placementId: 123 } },
          { bidder: 'rubicon', params: { accountId: 'abc' } },
        ],
      },
    ];
    pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

    const tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
    expect(tsBid.params?.bidderParams).toEqual({});
    expect(adUnits[0].bids.map((bid) => bid.bidder)).toEqual([
      'appnexus',
      'rubicon',
      'trustedServer',
    ]);
  });

  it('behaves normally when client-side bidders list is empty', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: [],
      serverSideBidders: ['appnexus', 'rubicon'],
    };

    const pbjs = installPrebidNpm();

    const adUnits = [
      {
        bids: [
          { bidder: 'appnexus', params: { placementId: 123 } },
          { bidder: 'rubicon', params: { accountId: 'abc' } },
        ],
      },
    ];
    pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

    const tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
    expect(tsBid.params.bidderParams).toEqual({
      appnexus: { placementId: 123 },
      rubicon: { accountId: 'abc' },
    });
  });

  it('still injects trustedServer when all bidders are client-side', () => {
    testWindow.__tsjs_prebid = {
      clientSideBidders: ['rubicon', 'appnexus'],
      serverSideBidders: ['openx', 'exampleServer'],
    };

    const pbjs = installPrebidNpm();

    const adUnits = [
      {
        bids: [
          { bidder: 'rubicon', params: { accountId: 'abc' } },
          { bidder: 'appnexus', params: { placementId: 123 } },
        ],
      },
    ];
    pbjs.requestBids({ adUnits } as unknown as RequestBidsArg);

    // trustedServer should still be present (even with empty bidderParams)
    const tsBid = adUnits[0].bids.find((b: TestBid) => b.bidder === 'trustedServer') as TestBid;
    expect(tsBid).toBeDefined();
    expect(tsBid.params.bidderParams).toEqual({});
  });
});

describe('prebid/rehost installer entry', () => {
  beforeEach(() => {
    vi.resetModules();
    testWindow.tsjs = { version: 'fixture-version' };
    delete testWindow.__tsjs_prebid;
  });

  afterEach(() => {
    testWindow.pbjs = mockPbjs;
    delete testWindow.tsjs;
    delete testWindow.googletag;
    vi.restoreAllMocks();
  });

  it('does not install against the early TSJS stub when the core API is missing', async () => {
    const registerBidAdapter = vi.fn();
    testWindow.pbjs = { ...mockPbjs, registerBidAdapter };
    testWindow.tsjs = { que: [] };
    const cmdPush = vi.fn();
    testWindow.googletag = { cmd: { push: cmdPush }, pubads: vi.fn() };
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});

    await import('../../../src/integrations/prebid/index');

    expect(registerBidAdapter).not.toHaveBeenCalled();
    expect(cmdPush).not.toHaveBeenCalled();
    expect(testWindow.__tsjsPrebidShimInstalled).toBeUndefined();
    expect(errorSpy).toHaveBeenCalledWith(
      expect.any(String),
      expect.any(String),
      expect.any(String),
      '[tsjs-prebid] window.tsjs core API is unavailable; skipping Prebid installation'
    );
  });

  it('preserves publisher userSync filters and delays through window load', async () => {
    const publisherUserSync = {
      syncEnabled: false,
      filterSettings: { image: { bidders: ['exampleBidder'], filter: 'exclude' } },
      auctionDelay: 175,
      syncDelay: 500,
    };
    const publisherConfig = { userSync: publisherUserSync };
    let effectiveUserSync = publisherUserSync;
    const setConfig = vi.fn((config: { userSync?: typeof publisherUserSync }) => {
      if (config.userSync) effectiveUserSync = config.userSync;
    });
    const livePbjs = { ...mockPbjs, setConfig, requestBids: vi.fn() };
    testWindow.pbjs = livePbjs;

    await import('../../../src/integrations/prebid/index');
    livePbjs.setConfig(publisherConfig);
    window.dispatchEvent(new Event('load'));

    expect(testWindow.__tsjsPrebidShimInstalled).toBe(true);
    expect(setConfig.mock.calls).toEqual([[{ debug: false }], [publisherConfig]]);
    expect(effectiveUserSync).toEqual(publisherUserSync);
  });

  it('installs identity hooks once without an adapter API or any GPT refresh hook', async () => {
    testWindow.__tsjs_prebid = { mode: 'identity', auctionEnabled: false };
    const originalRequestBids = Object.assign(vi.fn(), { before: vi.fn() });
    const onEvent = vi.fn();
    const processQueue = vi.fn();
    const livePbjs = {
      ...mockPbjs,
      registerBidAdapter: undefined,
      requestBids: originalRequestBids,
      onEvent,
      processQueue,
    };
    testWindow.pbjs = livePbjs;
    const cmdPush = vi.fn();
    testWindow.googletag = { cmd: { push: cmdPush }, pubads: vi.fn() };

    try {
      const { installPrebidNpm: install } = await import('../../../src/integrations/prebid/index');
      const wrapped = livePbjs.requestBids;
      install();

      expect(testWindow.__tsjsPrebidShimInstalled).toBe(true);
      expect(wrapped).not.toBe(originalRequestBids);
      expect(livePbjs.requestBids).toBe(wrapped);
      expect(originalRequestBids.before).toHaveBeenCalledOnce();
      expect(onEvent.mock.calls.map(([event]) => event)).toEqual(['bidRequested', 'beforePBSHttp']);
      expect(processQueue).not.toHaveBeenCalled();
      expect(cmdPush).not.toHaveBeenCalled();
    } finally {
      window.dispatchEvent(new PageTransitionEvent('pagehide'));
    }
  });

  it('keeps basic Prebid enabled when only the APS lifecycle API is unavailable', async () => {
    const registerBidAdapter = vi.fn();
    const onEvent = vi.fn();
    const originalRequestBids = vi.fn();
    const compatiblePbjs = {
      ...mockPbjs,
      registerBidAdapter,
      onEvent,
      requestBids: originalRequestBids,
      markWinningBidAsUsed: undefined,
      que: [] as Array<() => void>,
      cmd: [] as Array<() => void>,
    };
    testWindow.pbjs = compatiblePbjs;
    const originalRefresh = vi.fn();
    const pubads = { refresh: originalRefresh };
    const cmdPush = vi.fn((callback: () => void) => callback());
    testWindow.googletag = { cmd: { push: cmdPush }, pubads: () => pubads };
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});

    await import('../../../src/integrations/prebid/index');

    expect(registerBidAdapter).toHaveBeenCalledTimes(1);
    expect(compatiblePbjs.requestBids).not.toBe(originalRequestBids);
    expect(cmdPush).toHaveBeenCalledTimes(1);
    expect(pubads.refresh).not.toBe(originalRefresh);

    const adapter = registerBidAdapter.mock.calls[0][2] as TestAdapterSpec;
    const convertedBids = adapter.interpretResponse(
      {
        body: {
          seatbid: [
            {
              seat: 'appnexus',
              bid: [
                {
                  impid: 'ordinary-slot',
                  price: 2.5,
                  adm: '<div>ordinary creative</div>',
                  w: 300,
                  h: 250,
                },
              ],
            },
            {
              seat: 'aps',
              bid: [
                {
                  impid: 'aps-slot',
                  price: 3.5,
                  ext: { trusted_server: { renderer: apsRenderer() } },
                },
              ],
            },
          ],
        },
      },
      {
        tsjsBidRequests: [
          { adUnitCode: 'ordinary-slot', bidId: 'ordinary-request' },
          { adUnitCode: 'aps-slot', bidId: 'aps-request' },
        ],
      }
    );

    expect(convertedBids).toHaveLength(1);
    expect(convertedBids[0]).toEqual(
      expect.objectContaining({
        requestId: 'ordinary-request',
        bidderCode: 'appnexus',
        ad: '<div>ordinary creative</div>',
      })
    );
    expect(convertedBids).not.toEqual(
      expect.arrayContaining([expect.objectContaining({ bidderCode: 'aps' })])
    );
    expect(onEvent).not.toHaveBeenCalledWith('bidResponse', expect.any(Function));
    expect(
      warnSpy.mock.calls.some((args) =>
        args.some(
          (value) => typeof value === 'string' && value.includes('APS renderer bids disabled')
        )
      )
    ).toBe(true);
    expect(testWindow.__tsjsPrebidShimInstalled).toBe(true);

    warnSpy.mockRestore();
  });
});

describe('Prebid registered trace transport hooks', () => {
  function setup(...flags: unknown[]) {
    const flag = flags.length ? flags[0] : true;
    window.tsjs = {} as TsjsApi;
    window.__tsjs_trace_active = flag as boolean;
    if (flag === true) installTraceRuntime(window.tsjs);
    installPrebidNpm();
    return mockRegisterBidAdapter.mock.calls[
      mockRegisterBidAdapter.mock.calls.length - 1
    ]![2] as TestAdapterSpec;
  }
  function original(id: string, code = 'example-unit', bidderRequestId = 'example-request') {
    return {
      bidId: id,
      bidderRequestId,
      adUnitCode: code,
      bidder: 'trustedServer',
      mediaTypes: { banner: { sizes: [[300, 250]] } },
      params: {},
    };
  }
  function result() {
    return {
      body: {
        ext: {
          trusted_server: {
            trace_auction: {
              ...gptTransport(),
              evidence: { ...gptTransport().evidence!, source: 'auction_api' },
            },
          },
        },
      },
    };
  }
  beforeEach(() => {
    vi.useFakeTimers();
    mockRegisterBidAdapter.mockClear();
    mockGetConfig.mockReturnValue(3000);
    vi.spyOn(window.crypto, 'randomUUID').mockReturnValue('12345678-1234-4abc-8def-123456789abc');
  });
  afterEach(() => {
    window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: false }));
    vi.useRealTimers();
    vi.restoreAllMocks();
    delete window.tsjs;
    delete window.__tsjs_trace_active;
  });
  it.each([undefined, false, 'true', 1])(
    'adds no hooks, listeners, tokens or timers for gate %s',
    (flag) => {
      const listen = vi.spyOn(window, 'addEventListener');
      const uuid = window.crypto.randomUUID;
      const spec = setup(flag);
      expect(spec).not.toHaveProperty('onTimeout');
      expect(spec).not.toHaveProperty('onBidderError');
      const request = spec.buildRequests([original('first')]);
      expect(JSON.parse(request.data as unknown as string).adUnits[0]).not.toHaveProperty('ext');
      expect(uuid).not.toHaveBeenCalled();
      expect(listen.mock.calls.filter(([name]) => name === 'pagehide')).toHaveLength(0);
      expect(vi.getTimerCount()).toBe(0);
    }
  );
  it('uses final grouped units and consumes API transport before ordinary bid parsing exactly once', () => {
    const spec = setup();
    const input = [original('first'), original('second')];
    const request = spec.buildRequests(input);
    const payload = JSON.parse(request.data as unknown as string);
    expect(payload.adUnits).toHaveLength(1);
    expect(payload.adUnits[0].ext.trusted_server.trace_slot_ref).toBe(SLOT_TOKEN);
    expect(input[0]).not.toHaveProperty('ext');
    const received = result();
    Object.defineProperty(received.body, 'seatbid', {
      get() {
        expect(window.tsjs!.traceEvidence!.captureStatus()).toBe('complete');
        return [];
      },
    });
    expect(spec.interpretResponse(received, request)).toEqual([]);
    spec.interpretResponse(received, request);
    spec.onTimeout!([original('first')]);
    spec.onBidderError!({ error: new Error('private'), bidderRequest: { bids: input } });
    expect(window.tsjs!.traceEvidence!.snapshot().value?.serverAuctions).toHaveLength(1);
    expect(window.tsjs!.traceEvidence!.snapshot().value?.slotCorrelations).toEqual([]);
    expect(vi.getTimerCount()).toBe(0);
  });
  it('keeps unit floors on traced requests', () => {
    const spec = setup();
    const request = spec.buildRequests([
      { ...original('first'), getFloor: () => ({ currency: 'USD', floor: 0.6 }) },
    ]);
    const [unit] = JSON.parse(request.data as unknown as string).adUnits;
    expect(unit.ext.trusted_server.trace_slot_ref).toBe(SLOT_TOKEN);
    expect(unit).toMatchObject({ bidfloor: 0.6, bidfloorcur: 'USD' });
  });
  it('keeps registered auction context on traced requests', () => {
    // This block doesn't reset the injected config, so another test can leave
    // the auction switched off.
    delete testWindow.__tsjs_prebid;
    clearContextProviders();
    try {
      registerContextProvider('example', () => ({ example_segments: ['111', '222'] }));
      const spec = setup();

      const payload = JSON.parse(spec.buildRequests([original('first')]).data as unknown as string);

      expect(payload.adUnits[0].ext.trusted_server.trace_slot_ref).toBe(SLOT_TOKEN);
      expect(payload.config).toEqual({ example_segments: ['111', '222'] });
    } finally {
      clearContextProviders();
    }
  });
  it('isolates concurrent request IDs and consumes timeout/error only once before callbacks', () => {
    const spec = setup();
    const first = spec.buildRequests([original('first')]);
    const second = spec.buildRequests([original('second')]);
    const collector = window.tsjs!.traceEvidence!;
    expect(first).toBeDefined();
    spec.onTimeout!([original('first')]);
    spec.onBidderError!({
      error: {
        get message() {
          throw Error('private');
        },
      },
      bidderRequest: { bids: [original('first')] },
    });
    spec.interpretResponse(result(), second);
    expect(collector.captureStatus()).toBe('partial');
    expect(collector.snapshot().value?.serverAuctions).toHaveLength(1);
    expect(vi.getTimerCount()).toBe(0);
  });
  it('retains ordinary payload on throwing token generator and still observes independent evidence', () => {
    const spec = setup();
    vi.mocked(window.crypto.randomUUID).mockImplementation(() => {
      throw Error('private');
    });
    const request = spec.buildRequests([original('first')]);
    expect(JSON.parse(request.data as unknown as string).adUnits[0]).not.toHaveProperty('ext');
    spec.interpretResponse(result(), request);
    expect(window.tsjs!.traceEvidence!.captureStatus()).toBe('complete');
  });
  it('keeps missing optional evidence unobserved and malformed evidence bounded without changing bids', () => {
    const spec = setup();
    const absent = spec.buildRequests([original('first')]);
    expect(spec.interpretResponse({ body: {} }, absent)).toEqual([]);
    expect(window.tsjs!.traceEvidence!.captureStatus()).toBe('not_observed');
    const malformed = spec.buildRequests([original('second')]);
    expect(
      spec.interpretResponse(
        { body: { ext: { trusted_server: { trace_auction: null } } } },
        malformed
      )
    ).toEqual([]);
    expect(window.tsjs!.traceEvidence!.snapshot().value?.issues).toEqual([
      'evidence_validation_failed',
    ]);
  });
  it('clears BFCache markers, permits resumed requests, and destroys nonpersisted page timers', () => {
    const spec = setup();
    spec.buildRequests([original('first')]);
    expect(vi.getTimerCount()).toBe(1);
    window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true }));
    expect(vi.getTimerCount()).toBe(0);
    spec.onTimeout!([original('first')]);
    expect(window.tsjs!.traceEvidence!.captureStatus()).toBe('not_observed');
    const resumed = spec.buildRequests([original('second')]);
    expect(vi.getTimerCount()).toBe(1);
    window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: false }));
    expect(vi.getTimerCount()).toBe(0);
    spec.interpretResponse(result(), resumed);
    spec.buildRequests([original('third')]);
    expect(vi.getTimerCount()).toBe(0);
    expect(window.tsjs!.traceEvidence!.captureStatus()).toBe('not_observed');
  });
  it('uses distinct final unit refs while retaining all original bid IDs for one request', () => {
    const spec = setup();
    vi.mocked(window.crypto.randomUUID)
      .mockReturnValueOnce('12345678-1234-4abc-8def-123456789abc')
      .mockReturnValueOnce('22345678-1234-4abc-8def-123456789abc');
    const request = spec.buildRequests([
      original('first', 'unit-a'),
      original('second', 'unit-a'),
      original('third', 'unit-b'),
    ]);
    const payload = JSON.parse(request.data as unknown as string);
    expect(
      payload.adUnits.map(
        (unit: { ext: { trusted_server: { trace_slot_ref: string } } }) =>
          unit.ext.trusted_server.trace_slot_ref
      )
    ).toEqual([SLOT_TOKEN, 'ts-slot-22345678-1234-4abc-8def-123456789abc']);
    spec.onTimeout!([original('second')]);
    expect(window.tsjs!.traceEvidence!.captureStatus()).toBe('unavailable');
    spec.interpretResponse(result(), request);
    expect(window.tsjs!.traceEvidence!.snapshot().value?.serverAuctions).toEqual([]);
    expect(vi.getTimerCount()).toBe(0);
  });
  it('swallows throwing diagnostic callbacks while returning ordinary auction bids unchanged', () => {
    window.tsjs = {} as TsjsApi;
    window.__tsjs_trace_active = true;
    const collector = installTraceRuntime(window.tsjs)!;
    window.tsjs.traceEvidence = {
      ...collector,
      recordTransport: () => {
        throw Error('private-transport');
      },
      recordTransportFailure: () => {
        throw Error('private-failure');
      },
    };
    installPrebidNpm();
    const spec = mockRegisterBidAdapter.mock.calls[
      mockRegisterBidAdapter.mock.calls.length - 1
    ]![2] as TestAdapterSpec;
    const request = spec.buildRequests([original('first')]);
    const received = result();
    Object.assign(received.body, {
      seatbid: [
        {
          seat: 'example-bidder',
          bid: [
            { impid: 'example-unit', adm: '<div>Example creative</div>', price: 1, w: 300, h: 250 },
          ],
        },
      ],
    });
    expect(spec.interpretResponse(received, request)).toHaveLength(1);
    spec.buildRequests([original('second')]);
    expect(() => spec.onTimeout!([original('second')])).not.toThrow();
    expect(vi.getTimerCount()).toBe(0);
  });
  it('retires colliding live IDs while ordinary bid delivery and earlier capture remain intact', () => {
    const spec = setup();
    const collector = window.tsjs!.traceEvidence!;
    collector.recordTransport(result().body.ext.trusted_server.trace_auction);
    const first = spec.buildRequests([original('shared')]);
    const collision = spec.buildRequests([original('shared')]);
    expect(vi.getTimerCount()).toBe(2);
    spec.onTimeout!([original('shared')]);
    spec.onBidderError!({ error: Error('private'), bidderRequest: { bids: [original('shared')] } });
    const received = result();
    Object.assign(received.body, {
      seatbid: [
        {
          seat: 'example-bidder',
          bid: [{ impid: 'example-unit', adm: '<div>Example</div>', price: 1, w: 300, h: 250 }],
        },
      ],
    });
    expect(spec.interpretResponse(received, first)).toHaveLength(1);
    expect(spec.interpretResponse(received, collision)).toHaveLength(1);
    expect(collector.captureStatus()).toBe('complete');
    expect(collector.snapshot().value?.serverAuctions).toHaveLength(3);
  });
  it('keeps ordinary bid parsing when the optional request trace handle getter throws', () => {
    const spec = setup();
    const request = spec.buildRequests([original('first')]);
    Object.defineProperty(request, 'tracePending', {
      get: () => {
        throw Error('private-handle');
      },
    });
    const received = result();
    Object.assign(received.body, {
      seatbid: [
        {
          seat: 'example-bidder',
          bid: [{ impid: 'example-unit', adm: '<div>Example</div>', price: 1, w: 300, h: 250 }],
        },
      ],
    });
    expect(() => spec.interpretResponse(received, request)).not.toThrow();
    expect(spec.interpretResponse(received, request)).toHaveLength(1);
    expect(window.tsjs!.traceEvidence!.captureStatus()).toBe('not_observed');
  });
  it('declines trace setup if its lifecycle listener cannot install while registering the ordinary adapter', () => {
    const listen = window.addEventListener.bind(window);
    vi.spyOn(window, 'addEventListener').mockImplementation((type, listener, options) => {
      if (type === 'pagehide') throw Error('private-listener');
      listen(type, listener, options);
    });
    let spec!: TestAdapterSpec;
    expect(() => {
      spec = setup();
    }).not.toThrow();
    expect(spec).not.toHaveProperty('onTimeout');
    expect(spec).not.toHaveProperty('onBidderError');
    const request = spec.buildRequests([original('first')]);
    expect(JSON.parse(request.data as unknown as string).adUnits[0]).not.toHaveProperty('ext');
    expect(vi.getTimerCount()).toBe(0);
  });
  it('retains valid capped server evidence from a 65-unit request without changing ordinary bids', () => {
    const spec = setup();
    let generated = 0;
    vi.mocked(window.crypto.randomUUID).mockImplementation(
      () =>
        `${(++generated).toString(16).padStart(8, '0')}-1234-4abc-8def-123456789abc` as ReturnType<
          Crypto['randomUUID']
        >
    );
    const requests = Array.from({ length: 65 }, (_, index) =>
      original(`bid-${index}`, `unit-${index}`)
    );
    const request = spec.buildRequests(requests);
    const payload = JSON.parse(request.data as unknown as string);
    const envelope = gptTransport();
    envelope.evidence.source = 'auction_api';
    envelope.evidence.truncation.omitted_slots = 1;
    envelope.evidence.slots = payload.adUnits
      .slice(0, 64)
      .map((unit: { ext: { trusted_server: { trace_slot_ref: string } } }, index: number) => ({
        ...envelope.evidence.slots[0]!,
        slot_number: index + 1,
        slot_ref: unit.ext.trusted_server.trace_slot_ref,
      }));
    const received = {
      body: {
        ext: { trusted_server: { trace_auction: envelope } },
        seatbid: [
          {
            seat: 'example-bidder',
            bid: [{ impid: 'unit-64', adm: '<div>Example</div>', price: 1, w: 300, h: 250 }],
          },
        ],
      },
    };
    expect(payload.adUnits).toHaveLength(65);
    expect(spec.interpretResponse(received, request)).toHaveLength(1);
    const capture = window.tsjs!.traceEvidence!.snapshot().value!;
    expect(capture.serverAuctions).toHaveLength(1);
    expect(capture.serverAuctions[0]!.slots).toHaveLength(64);
    expect(capture.serverAuctions[0]!.truncation.omitted_slots).toBe(1);
    expect(capture.slotCorrelations).toEqual([]);
    expect(window.tsjs!.traceEvidence!.captureStatus()).toBe('complete');
    expect(vi.getTimerCount()).toBe(0);
  });
  it('keeps over-cap exact response capture and never attributes unseen colliding timeout IDs', () => {
    const spec = setup();
    const first = spec.buildRequests([original('bid-2048')]);
    const large = spec.buildRequests(
      Array.from({ length: 2049 }, (_, index) => original(`bid-${index}`))
    );
    const later = spec.buildRequests([original('bid-2047')]);
    spec.onTimeout!([original('bid-2048'), original('bid-2047')]);
    spec.onBidderError!({
      error: Error('private'),
      bidderRequest: { bids: [original('bid-2048')] },
    });
    const collector = window.tsjs!.traceEvidence!;
    expect(collector.captureStatus()).toBe('not_observed');
    expect(collector.snapshot().value?.issues).toEqual(['correlation_unavailable']);
    for (const request of [first, large, later])
      expect(spec.interpretResponse(result(), request)).toEqual([]);
    expect(collector.captureStatus()).toBe('complete');
    expect(collector.snapshot().value?.serverAuctions).toHaveLength(3);
    expect(vi.getTimerCount()).toBe(0);
  });
  it('does not add a second lifecycle listener on repeated shim installation', () => {
    const listen = vi.spyOn(window, 'addEventListener');
    setup();
    installPrebidNpm();
    expect(listen.mock.calls.filter(([name]) => name === 'pagehide')).toHaveLength(1);
  });
  it.each(['timeout', 'error'])(
    'ignores a retired %s hook when a newer request reuses the original bid ID',
    (mode) => {
      const spec = setup();
      const old = original('reused', 'example-unit', 'request-old');
      const first = spec.buildRequests([old]);
      spec.interpretResponse(result(), first);
      const next = spec.buildRequests([original('reused', 'example-unit', 'request-new')]);
      if (mode === 'timeout') spec.onTimeout!([old]);
      else spec.onBidderError!({ error: Error('private'), bidderRequest: { bids: [old] } });
      expect(vi.getTimerCount()).toBe(1);
      expect(window.tsjs!.traceEvidence!.snapshot().value?.issues).toEqual([
        'correlation_unavailable',
      ]);
      spec.interpretResponse(result(), next);
      expect(window.tsjs!.traceEvidence!.snapshot().value?.serverAuctions).toHaveLength(2);
      expect(vi.getTimerCount()).toBe(0);
    }
  );
});
