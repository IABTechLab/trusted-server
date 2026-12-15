// Drift test: Trusted Server's Permutive bidder fragments must equal what
// Prebid's own `permutiveRtdProvider` writes for the same storage and settings.
// The module comes from the `prebid.js` package this library depends on, so a
// Prebid upgrade that changes the module fails here.
import { afterEach, beforeAll, beforeEach, describe, expect, it } from 'vitest';

import {
  MAX_PERMUTIVE_BIDDER_ORTB2_BYTES,
  computePermutiveBidderOrtb2,
  getPermutiveBidderOrtb2,
  getPermutiveModuleConfig,
  getPermutiveSegmentData,
} from '../../../src/integrations/permutive/bidder_ortb2';

interface PrebidPermutiveModule {
  getModuleConfig(customModuleConfig: unknown): { params: { maxSegs: number } };
  getSegments(maxSegs: number): unknown;
  setBidderRtb(
    bidderOrtb2: Record<string, unknown>,
    moduleConfig: unknown,
    segments: unknown
  ): void;
  permutiveSubmodule: { init(moduleConfig: unknown, userConsent: unknown): boolean };
}

type TestWindow = Window & { pbjs?: unknown; permutive?: unknown };

let prebid: PrebidPermutiveModule;

beforeAll(async () => {
  // Prebid's storage manager runs through hooks that queue until ready.
  const { hook } = (await import('prebid.js/src/hook.js')) as unknown as {
    hook: { ready(): void };
  };
  hook.ready();
  prebid =
    (await import('prebid.js/modules/permutiveRtdProvider.js')) as unknown as PrebidPermutiveModule;
});

function seed(entries: Record<string, unknown>): void {
  for (const [key, value] of Object.entries(entries)) {
    localStorage.setItem(key, typeof value === 'string' ? value : JSON.stringify(value));
  }
}

/** Install a `pbjs` whose `realTimeData` holds `provider`, or none. */
function setPublisherProvider(provider?: Record<string, unknown>): void {
  const win = window as TestWindow;
  if (!provider) {
    delete win.pbjs;
    return;
  }
  win.pbjs = {
    getConfig: (path: string) =>
      path === 'realTimeData'
        ? { auctionDelay: 50, dataProviders: [{ name: 'other' }, provider] }
        : undefined,
  };
}

/** What Prebid's module writes into an empty `ortb2Fragments.bidder`. */
function prebidBidderOrtb2(provider?: Record<string, unknown>): Record<string, unknown> {
  const moduleConfig = prebid.getModuleConfig(provider);
  const bidderOrtb2: Record<string, unknown> = {};
  // `readAndSetCohorts` runs `setBidderRtb` inside `makeSafe`, keeping what
  // was written before a throw.
  try {
    prebid.setBidderRtb(bidderOrtb2, moduleConfig, prebid.getSegments(moduleConfig.params.maxSegs));
  } catch {
    // Keep the partial output, as Prebid does.
  }
  return bidderOrtb2;
}

function expectMatchesPrebid(provider?: Record<string, unknown>): Record<string, unknown> {
  setPublisherProvider(provider);
  const expected = prebidBidderOrtb2(provider);
  expect(Object.keys(expected).length).toBeGreaterThan(0);
  expect(getPermutiveBidderOrtb2()).toEqual(expected);
  return expected;
}

const fullStorage = {
  _pcrprs: ['20000001', '20000002'],
  _ppam: ['30000001', 30000002],
  _psegs: ['123', '1000001', 1000002, 'abc'],
  _pssps: { ssps: ['ix', 'pubmatic'], cohorts: ['40000001', '40000002', 40000003] },
  _pindexs: ['ix-1', 'ix-2'],
  _prubicons: ['rubicon-1'],
  _papns: [50000001],
  _pdfps: ['gam-1'],
  _ppsts: { '600': [101, 102], '601': ['201'] },
};

describe('Permutive bidder ortb2 matches Prebid permutiveRtdProvider', () => {
  beforeEach(() => {
    localStorage.clear();
    setPublisherProvider();
    delete (window as TestWindow).permutive;
  });

  afterEach(() => {
    localStorage.clear();
    setPublisherProvider();
    delete (window as TestWindow).permutive;
    // Reset the module's cached Permutive platform config.
    prebid.permutiveSubmodule.init({}, {});
  });

  it('with acBidders from the publisher realTimeData entry', () => {
    seed(fullStorage);
    const expected = expectMatchesPrebid({
      name: 'permutive',
      waitForIt: true,
      params: { acBidders: ['appnexus', 'rubicon', 'exampleBidder'] },
    });
    expect(Object.keys(expected).sort()).toEqual(
      ['appnexus', 'exampleBidder', 'ix', 'pubmatic', 'rubicon'].sort()
    );
  });

  it('without a realTimeData entry, using Permutive SSPs and defaults', () => {
    seed(fullStorage);
    const expected = expectMatchesPrebid(undefined);
    expect(Object.keys(expected).sort()).toEqual(['ix', 'pubmatic']);
  });

  it('when pbjs exists but has no permutive provider', () => {
    seed(fullStorage);
    (window as TestWindow).pbjs = {
      getConfig: () => ({ dataProviders: [{ name: 'other', params: { acBidders: ['x'] } }] }),
    };
    expect(getPermutiveBidderOrtb2()).toEqual(prebidBidderOrtb2(undefined));
  });

  it('for an SSP in both acBidders and the Permutive SSP list', () => {
    seed({
      ...fullStorage,
      _pcrprs: ['20000001', '40000001'],
      _pssps: { ssps: ['ix'], cohorts: ['40000001', '40000002'] },
    });
    const expected = expectMatchesPrebid({ name: 'permutive', params: { acBidders: ['ix'] } });
    expect(expected.ix).toMatchObject({
      user: {
        data: [
          {
            name: 'permutive.com',
            segment: [
              { id: '20000001' },
              { id: '40000001' },
              { id: '30000001' },
              { id: '30000002' },
              { id: '1000001' },
              { id: '1000002' },
              { id: '40000002' },
            ],
          },
          { name: 'permutive', segment: [{ id: 'ix-1' }, { id: 'ix-2' }] },
          { name: 'permutive.com', ext: { segtax: 600 } },
          { name: 'permutive.com', ext: { segtax: 601 } },
        ],
      },
    });
  });

  it('caps segments at maxSegs', () => {
    seed(fullStorage);
    const expected = expectMatchesPrebid({
      name: 'permutive',
      params: { acBidders: ['appnexus', 'ix'], maxSegs: 2 },
    });
    expect(
      (expected.ix as { user: { data: Array<{ segment: unknown[] }> } }).user.data[0].segment
    ).toHaveLength(2);
  });

  it('writes topics with numeric segtax', () => {
    seed({ _pssps: { ssps: ['pubmatic'], cohorts: ['1'] }, _ppsts: { '600': [1, 2], '620': [] } });
    const expected = expectMatchesPrebid(undefined);
    expect((expected.pubmatic as { user: { data: unknown[] } }).user.data).toEqual([
      { name: 'permutive.com', segment: [{ id: '1' }] },
      { name: 'permutive', segment: [] },
      { name: 'permutive.com', ext: { segtax: 600 }, segment: [{ id: '1' }, { id: '2' }] },
      { name: 'permutive.com', ext: { segtax: 620 }, segment: [] },
    ]);
  });

  it('applies the iab transformation', () => {
    seed(fullStorage);
    const expected = expectMatchesPrebid({
      name: 'permutive',
      params: {
        acBidders: ['appnexus'],
        transformations: [
          { id: 'iab', config: { segtax: 4, iabIds: { '20000001': '9', '1000001': '10' } } },
          { id: 'unknown', config: {} },
        ],
      },
    });
    expect((expected.appnexus as { user: { data: unknown[] } }).user.data[1]).toEqual({
      name: 'permutive.com',
      ext: { segtax: 4 },
      segment: [{ id: '9' }, { id: '10' }],
    });
  });

  it('merges params from the Permutive SDK', () => {
    seed(fullStorage);
    (window as TestWindow).permutive = {
      addons: {
        prebid: { getPermutiveRtdConfig: () => ({ acBidders: ['openx', 'appnexus'], maxSegs: 3 }) },
      },
    };
    const expected = expectMatchesPrebid({
      name: 'permutive',
      params: { acBidders: ['appnexus'] },
    });
    expect(Object.keys(expected).sort()).toEqual(['appnexus', 'ix', 'openx', 'pubmatic']);
  });

  it('merges params cached by the Permutive SDK when the SDK is absent', () => {
    seed({ ...fullStorage, 'permutive-prebid-rtd': { acBidders: ['openx'], maxSegs: 1 } });
    // Prebid reads the cache when the module initializes.
    prebid.permutiveSubmodule.init({}, {});
    const expected = expectMatchesPrebid({ name: 'permutive', params: {} });
    expect(Object.keys(expected).sort()).toEqual(['ix', 'openx', 'pubmatic']);
  });

  it('lowers maxSegs to fit the auction body budget, as Prebid writes at that maxSegs', () => {
    // Ten bidders with 500 cohorts each serialize to several hundred KiB.
    const cohorts = Array.from({ length: 500 }, (_, i) => String(20000000 + i));
    seed({ _pcrprs: cohorts, _pssps: { ssps: [], cohorts: [] } });
    const acBidders = Array.from({ length: 10 }, (_, i) => `exampleBidder${i}`);
    const provider = { name: 'permutive', params: { acBidders } };
    setPublisherProvider(provider);
    expect(JSON.stringify(prebidBidderOrtb2(provider)).length).toBeGreaterThan(
      MAX_PERMUTIVE_BIDDER_ORTB2_BYTES
    );

    const trimmed = getPermutiveBidderOrtb2();

    expect(JSON.stringify(trimmed).length).toBeLessThanOrEqual(MAX_PERMUTIVE_BIDDER_ORTB2_BYTES);
    // 500 halves to 250, which is still too large, then to 125.
    const atHalf = { name: 'permutive', params: { acBidders, maxSegs: 250 } };
    const atQuarter = { name: 'permutive', params: { acBidders, maxSegs: 125 } };
    expect(JSON.stringify(prebidBidderOrtb2(atHalf)).length).toBeGreaterThan(
      MAX_PERMUTIVE_BIDDER_ORTB2_BYTES
    );
    expect(trimmed).toEqual(prebidBidderOrtb2(atQuarter));
  });

  it('with malformed storage values', () => {
    seed({
      _pcrprs: 'not-json',
      _ppam: { not: 'a list' },
      _psegs: ['1000001'],
      _pssps: 5,
      _pindexs: 'null',
      _papns: { a: 1 },
      _ppsts: [['1'], 'x'],
    });
    expectMatchesPrebid({ name: 'permutive', params: { acBidders: ['appnexus', 'ix'] } });
  });
});

describe('getPermutiveBidderOrtb2', () => {
  beforeEach(() => {
    localStorage.clear();
    setPublisherProvider();
  });

  afterEach(() => {
    localStorage.clear();
    setPublisherProvider();
  });

  it('returns undefined when storage is empty', () => {
    setPublisherProvider({ name: 'permutive', params: { acBidders: ['appnexus'] } });
    expect(getPermutiveBidderOrtb2()).toBeUndefined();
  });

  it('returns undefined when storage is malformed', () => {
    seed({ _pcrprs: 'not-json', _pssps: '{"ssps": "ix"}', _ppsts: 'nope' });
    setPublisherProvider({ name: 'permutive', params: { acBidders: ['appnexus'] } });
    expect(getPermutiveBidderOrtb2()).toBeUndefined();
  });

  it('returns undefined when no bidder is configured', () => {
    seed({ _pcrprs: ['20000001'] });
    expect(getPermutiveBidderOrtb2()).toBeUndefined();
  });

  it('ignores a getConfig that throws', () => {
    seed({ _pssps: { ssps: ['ix'], cohorts: ['1'] } });
    (window as TestWindow).pbjs = {
      getConfig: () => {
        throw new Error('not ready');
      },
    };
    expect(Object.keys(getPermutiveBidderOrtb2() ?? {})).toEqual(['ix']);
  });

  it('returns fragments under the byte budget unchanged', () => {
    seed(fullStorage);
    setPublisherProvider({ name: 'permutive', params: { acBidders: ['appnexus'] } });
    const fragments = getPermutiveBidderOrtb2();
    expect(getPermutiveBidderOrtb2(window, JSON.stringify(fragments).length)).toEqual(fragments);
  });

  it('omits the fragments when one cohort per list still exceeds the budget', () => {
    seed(fullStorage);
    setPublisherProvider({ name: 'permutive', params: { acBidders: ['appnexus'] } });
    expect(getPermutiveBidderOrtb2(window, 100)).toBeUndefined();
  });

  it('halves from the longest cohort list when maxSegs is larger', () => {
    seed({ _pcrprs: ['20000001', '20000002', '20000003', '20000004'] });
    const provider = { name: 'permutive', params: { acBidders: ['appnexus'], maxSegs: 1000 } };
    setPublisherProvider(provider);
    const atTwo = computePermutiveBidderOrtb2(
      { params: { acBidders: ['appnexus'], maxSegs: 2 } },
      getPermutiveSegmentData(2)
    );
    // Four cohorts don't fit; two do. Halving from maxSegs 1000 instead of the
    // four cohorts sent would step 7, 3, 1 and skip 2.
    const budget = JSON.stringify(atTwo).length;
    expect(getPermutiveBidderOrtb2(window, budget)).toEqual(atTwo);
  });

  it('stops at a malformed transformation like Prebid', () => {
    seed({ _pcrprs: ['20000001'] });
    const provider = {
      name: 'permutive',
      params: { acBidders: ['appnexus', 'rubicon'], transformations: [{ id: 'iab' }] },
    };
    setPublisherProvider(provider);
    expect(prebidBidderOrtb2(provider)).toEqual({});
    expect(
      computePermutiveBidderOrtb2(getPermutiveModuleConfig(), getPermutiveSegmentData(500))
    ).toEqual({});
  });
});
