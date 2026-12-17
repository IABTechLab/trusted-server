import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

import type { AuctionBidData, AuctionSlot, TsjsApi } from '../../src/core/types';

const ORIGINAL_FETCH = global.fetch;

describe('core/index', () => {
  beforeEach(() => {
    vi.resetModules();
    document.body.innerHTML = '';
    delete window.tsjs;
    delete window.__tsjs_trace_active;
  });

  afterEach(() => {
    global.fetch = ORIGINAL_FETCH;
    delete (globalThis as Record<PropertyKey, unknown>)[Symbol.for('trusted-server.logLevel')];
  });

  it('initializes the publisher API on a page without edge-injected state', async () => {
    const { requestAds } = await import('../../src/core/request');
    await import('../../src/core/index');
    const api = window.tsjs as TsjsApi;

    expect(api.version).toEqual(expect.any(String));
    expect(Array.isArray(api.que)).toBe(true);
    // With nothing queued before load, a push must still run at once.
    const immediate = vi.fn();
    api.que.push(immediate);
    expect(immediate).toHaveBeenCalledTimes(1);
    expect(immediate.mock.instances[0]).toBe(api);
    expect(api.adSlots).toEqual([]);
    expect(api.bids).toEqual({});
    expect(api.requestAds).toBe(requestAds);

    api.setConfig!({ logLevel: 'error' });
    expect(api.getConfig!().logLevel).toBe('error');
  });
  it('installs the literal gated shared trace facade before queued publisher callbacks', async () => {
    window.__tsjs_trace_active = true;
    let observed: unknown;
    const queued = vi.fn(function (this: TsjsApi) {
      observed = this.traceEvidence;
    });
    window.tsjs = { que: [queued] } as unknown as TsjsApi;

    await import('../../src/core/index');
    const api = window.tsjs as TsjsApi;
    expect(queued).toHaveBeenCalledTimes(1);
    expect(queued.mock.instances[0]).toBe(api);
    expect(observed).toBeDefined();
    expect(observed).toBe(api.traceEvidence);

    const immediate = vi.fn();
    api.que.push(immediate);
    expect(immediate).toHaveBeenCalledTimes(1);
    expect(immediate.mock.instances[0]).toBe(api);
  });
  it('runs queued callbacks with the API as this when trace is off', async () => {
    const queued = vi.fn();
    window.tsjs = { que: [queued] } as unknown as TsjsApi;

    await import('../../src/core/index');
    const api = window.tsjs as TsjsApi;
    expect(queued).toHaveBeenCalledTimes(1);
    expect(queued.mock.instances[0]).toBe(api);

    const immediate = vi.fn();
    api.que.push(immediate);
    expect(immediate).toHaveBeenCalledTimes(1);
    expect(immediate.mock.instances[0]).toBe(api);
  });
  it.each([undefined, false, 'true', 1])(
    'keeps the trace facade absent for nonliteral gate %s',
    async (active) => {
      window.__tsjs_trace_active = active;
      await import('../../src/core/index');
      expect(window.tsjs?.traceEvidence).toBeUndefined();
    }
  );

  it('preserves edge-injected adSlots and bids set before the bundle loads', async () => {
    window.tsjs = {
      adSlots: [{ id: 'pre-injected' } as AuctionSlot],
      bids: { 'pre-injected': { hb_pb: '1.00' } } as Record<string, AuctionBidData>,
    } as TsjsApi;

    await import('../../src/core/index');

    expect(window.tsjs!.adSlots).toEqual([{ id: 'pre-injected' }]);
    expect(window.tsjs!.bids).toEqual({ 'pre-injected': { hb_pb: '1.00' } });
  });

  it('renders registered ad units using core rendering helpers', async () => {
    await import('../../src/core/index');
    const api = window.tsjs as TsjsApi;

    api.addAdUnits({
      code: 'slot-1',
      mediaTypes: {
        banner: {
          sizes: [
            [320, 50],
            [300, 250],
          ],
        },
      },
    });
    api.renderAllAdUnits();
    expect(document.body.querySelectorAll('[id]')).toHaveLength(1);
    expect(document.getElementById('slot-1')?.textContent).toContain('320x50');

    api.addAdUnits([
      { code: 'slot-2', mediaTypes: { banner: { sizes: [[336, 280]] } } },
      { code: 'slot-3', mediaTypes: { banner: { sizes: [[728, 90]] } } },
    ]);
    api.renderAdUnit('slot-2');
    expect(document.getElementById('slot-2')?.textContent).toContain('336x280');

    document.body.innerHTML = '';
    api.renderAllAdUnits();
    expect(
      ['slot-1', 'slot-2', 'slot-3'].map((id) => document.getElementById(id)?.textContent ?? '')
    ).toEqual([
      expect.stringContaining('320x50'),
      expect.stringContaining('336x280'),
      expect.stringContaining('728x90'),
    ]);
  });
});
