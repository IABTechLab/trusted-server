import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

type TestWindow = Window & { pbjs?: unknown };

function setPermutiveProvider(params: Record<string, unknown>): void {
  (window as TestWindow).pbjs = {
    getConfig: (path: string) =>
      path === 'realTimeData' ? { dataProviders: [{ name: 'permutive', params }] } : undefined,
  };
}

describe('Permutive auction context', () => {
  let getPermutiveContext: () => Record<string, unknown> | undefined;

  beforeEach(async () => {
    await vi.resetModules();
    localStorage.clear();
    delete (window as TestWindow).pbjs;
    ({ getPermutiveContext } = await import('../../../src/integrations/permutive/context'));
  });

  afterEach(() => {
    localStorage.clear();
    delete (window as TestWindow).pbjs;
  });

  it('returns permutive_segments and permutive_bidder_ortb2', () => {
    localStorage.setItem(
      'permutive-app',
      JSON.stringify({ core: { cohorts: { all: ['111', '222'] } } })
    );
    localStorage.setItem('_pcrprs', JSON.stringify(['20000001']));
    localStorage.setItem('_pssps', JSON.stringify({ ssps: ['ix'], cohorts: ['40000001'] }));
    setPermutiveProvider({ acBidders: ['appnexus'] });

    const context = getPermutiveContext();

    expect(context?.permutive_segments).toEqual(['111', '222']);
    expect(Object.keys(context?.permutive_bidder_ortb2 as object).sort()).toEqual([
      'appnexus',
      'ix',
    ]);
    expect(context?.permutive_bidder_ortb2).toEqual({
      appnexus: {
        user: {
          data: [
            { name: 'permutive.com', segment: [{ id: '20000001' }] },
            { name: 'permutive', segment: [] },
          ],
          keywords: 'p_standard=20000001,p_standard_aud=40000001',
          ext: { data: { p_standard: ['20000001'] } },
        },
        site: { ext: { permutive: { p_standard: ['20000001'] } } },
      },
      ix: {
        user: {
          data: [
            { name: 'permutive.com', segment: [{ id: '40000001' }] },
            { name: 'permutive', segment: [] },
          ],
          keywords: 'p_standard=40000001,p_standard_aud=40000001',
          ext: { data: { p_standard: ['40000001'] } },
        },
        site: { ext: { permutive: { p_standard: ['40000001'] } } },
      },
    });
  });

  it('keeps the bidder fragments out of permutive_segments', () => {
    localStorage.setItem('_pssps', JSON.stringify({ ssps: ['ix'], cohorts: ['40000001'] }));

    const context = getPermutiveContext();

    expect(context).not.toHaveProperty('permutive_segments');
    expect(Object.keys(context?.permutive_bidder_ortb2 as object)).toEqual(['ix']);
  });

  it('returns only permutive_segments when no bidder has cohorts', () => {
    localStorage.setItem('permutive-app', JSON.stringify({ core: { cohorts: { all: ['111'] } } }));
    setPermutiveProvider({ acBidders: ['appnexus'] });

    expect(getPermutiveContext()).toEqual({ permutive_segments: ['111'] });
  });

  it('returns nothing when storage is empty', () => {
    setPermutiveProvider({ acBidders: ['appnexus'] });

    expect(getPermutiveContext()).toBeUndefined();
  });

  it('returns nothing when storage is malformed', () => {
    localStorage.setItem('permutive-app', 'not-json');
    localStorage.setItem('_pcrprs', 'not-json');
    localStorage.setItem('_pssps', JSON.stringify({ ssps: 'ix', cohorts: 7 }));
    localStorage.setItem('_ppsts', JSON.stringify(42));
    setPermutiveProvider({ acBidders: ['appnexus'] });

    expect(getPermutiveContext()).toBeUndefined();
  });

  it('is registered as the permutive context provider', async () => {
    vi.useFakeTimers();
    try {
      localStorage.setItem('_pssps', JSON.stringify({ ssps: ['ix'], cohorts: ['40000001'] }));
      await import('../../../src/integrations/permutive/index');
      const { collectContext } = await import('../../../src/core/context');

      expect(Object.keys(collectContext())).toEqual(['permutive_bidder_ortb2']);
    } finally {
      vi.useRealTimers();
    }
  });
});
