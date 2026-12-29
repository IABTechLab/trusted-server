import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { GppApi, GppWindow } from '../../../src/shared/gpp_capture';
import { cmp, ready, usnat } from '../../helpers/gpp_cmp';

type TestWindow = GppWindow & {
  pbjs?: unknown;
  __tsjs_permutive?: { sendBidderOrtb2?: unknown };
};

const testWindow = window as TestWindow;

function setPermutiveProvider(params: unknown): void {
  testWindow.pbjs = {
    getConfig: (path: string) =>
      path === 'realTimeData' ? { dataProviders: [{ name: 'permutive', params }] } : undefined,
  };
}

function clearPage(): void {
  localStorage.clear();
  delete testWindow.pbjs;
  delete testWindow.__tsjs_permutive;
  delete testWindow.__gpp;
}

describe('Permutive auction context', () => {
  let getPermutiveContext: () => Record<string, unknown> | undefined;

  beforeEach(async () => {
    await vi.resetModules();
    clearPage();
    testWindow.__tsjs_permutive = { sendBidderOrtb2: true };
    ({ getPermutiveContext } = await import('../../../src/integrations/permutive/context'));
  });

  afterEach(clearPage);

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

  it.each([
    ['null', null],
    ['a string', 'invalid'],
    ['a list', ['invalid']],
  ])('keeps permutive_segments when the provider params are %s', (_name, params) => {
    localStorage.setItem('permutive-app', JSON.stringify({ core: { cohorts: { all: ['111'] } } }));
    localStorage.setItem('_pssps', JSON.stringify({ ssps: ['ix'], cohorts: ['40000001'] }));
    setPermutiveProvider(params);

    const context = getPermutiveContext();

    expect(context?.permutive_segments).toEqual(['111']);
    expect(Object.keys(context?.permutive_bidder_ortb2 as object)).toEqual(['ix']);
  });

  describe('sending permutive_bidder_ortb2', () => {
    const refused = { usnat: usnat({ SaleOptOut: 1 }) };
    const allowed = { usnat: usnat() };
    const reading = (parsedSections: Record<string, unknown>, applicableSections = [7]) => ({
      ...ready('synthetic-gpp', applicableSections),
      parsedSections,
    });
    const legacyCmp =
      (consent: unknown, cmpStatus = 'loaded'): GppApi =>
      (command) =>
        command === 'ping' ? { gppVersion: '1.0', cmpStatus } : consent;

    function contextKeys(): string[] {
      return Object.keys(getPermutiveContext() ?? {}).sort();
    }

    beforeEach(() => {
      localStorage.setItem(
        'permutive-app',
        JSON.stringify({ core: { cohorts: { all: ['111'] } } })
      );
      localStorage.setItem('_pssps', JSON.stringify({ ssps: ['ix'], cohorts: ['40000001'] }));
    });

    it.each([
      ['no page config', undefined],
      ['an empty page config', {}],
      ['the key not allowed', { sendBidderOrtb2: false }],
      ['a value other than true', { sendBidderOrtb2: 'true' }],
    ])('leaves it out with %s', (_name, config) => {
      testWindow.__tsjs_permutive = config;

      expect(contextKeys()).toEqual(['permutive_segments']);
    });

    it.each<[string, () => GppApi]>([
      ['a refusal in the applicable section', () => cmp(reading(refused)).api],
      ['a refusal in a parsed section with none applicable', () => cmp(reading(refused, [])).api],
      [
        'a refusal without applicableSections',
        () => cmp({ ...reading(refused), applicableSections: undefined }).api,
      ],
      ['a refusal from a GPP 1.0 CMP', () => legacyCmp(reading(refused))],
    ])('leaves it out and keeps permutive_segments with %s', (_name, api) => {
      testWindow.__gpp = api();

      expect(contextKeys()).toEqual(['permutive_segments']);
    });

    it.each<[string, () => GppApi | undefined]>([
      ['no GPP API', () => undefined],
      ['no refusal', () => cmp(reading(allowed)).api],
      ['a refusal in a section that does not apply', () => cmp(reading(refused, [8])).api],
      ['[-1]', () => cmp(reading(refused, [-1])).api],
      ['a CMP without parsed sections', () => cmp(ready()).api],
      [
        'a CMP that is not ready',
        () => cmp({ ...reading(refused), signalStatus: 'not ready' }).api,
      ],
      ['a GPP 1.0 CMP still loading', () => legacyCmp(reading(refused), 'loading')],
      [
        'a CMP that throws',
        () => () => {
          throw new Error('synthetic CMP failure');
        },
      ],
    ])('sends it with %s', (_name, api) => {
      testWindow.__gpp = api();

      expect(contextKeys()).toEqual(['permutive_bidder_ortb2', 'permutive_segments']);
    });

    it('follows a choice saved between auctions and keeps it while the CMP is not ready', () => {
      const vendor = cmp(reading(allowed));
      testWindow.__gpp = vendor.api;
      expect(contextKeys()).toContain('permutive_bidder_ortb2');

      vendor.change(reading(refused));
      expect(contextKeys()).not.toContain('permutive_bidder_ortb2');

      vendor.change({ ...reading(allowed), signalStatus: 'not ready' });
      expect(contextKeys()).not.toContain('permutive_bidder_ortb2');

      vendor.change(reading(allowed));
      expect(contextKeys()).toContain('permutive_bidder_ortb2');
    });

    it('applies an asynchronous ping answer to the next auction', () => {
      const pending: Array<() => void> = [];
      const vendor = cmp(reading(refused));
      testWindow.__gpp = (command, callback, parameter) => {
        pending.push(() => vendor.api(command, callback, parameter));
      };
      expect(contextKeys()).toContain('permutive_bidder_ortb2');

      pending.forEach((answer) => answer());

      expect(contextKeys()).not.toContain('permutive_bidder_ortb2');
    });

    it('does not ask the CMP when the server does not keep the key', () => {
      const vendor = cmp(reading(refused));
      testWindow.__gpp = vendor.api;
      testWindow.__tsjs_permutive = undefined;

      getPermutiveContext();

      expect(vendor.api).not.toHaveBeenCalled();
    });
  });
});
