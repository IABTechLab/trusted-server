import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { GppWindow } from '../../../src/shared/gpp_capture';
import { createGppReader } from '../../../src/integrations/prebid/gpp_reader';
import { cmp, ready, startupCmp } from '../../helpers/gpp_cmp';

describe('GPP reader', () => {
  const target = window as GppWindow;

  beforeEach(() => {
    delete target.__gpp;
  });

  afterEach(() => {
    delete target.__gpp;
  });

  it('does not replay mutable CMP data but forwards new readings to late listeners', () => {
    const core = { SaleOptOut: 1 };
    const vendor = cmp({ ...ready(), parsedSections: { usnat: core } });
    target.__gpp = vendor.api;
    const reader = createGppReader(target);
    const first = vi.fn();
    reader.onConsent(first);
    reader.start();
    expect(first).toHaveBeenCalledOnce();

    core.SaleOptOut = 2;
    vendor.change({ ...ready(), signalStatus: 'not ready', parsedSections: { usnat: core } });
    const second = vi.fn();
    reader.onConsent(second);
    expect(second).not.toHaveBeenCalled();

    vendor.change(ready('synthetic-gpp-opt-out', [7, 8]));
    expect(first).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-opt-out',
      applicableSections: [7, 8],
    });
    expect(second).toHaveBeenCalledExactlyOnceWith(first.mock.calls[1][0]);
  });

  it('delivers every synchronous startup reading to listeners added before start', () => {
    target.__gpp = startupCmp(ready('synthetic-gpp-first'), ready('synthetic-gpp-second'));
    const reader = createGppReader(target);
    const listener = vi.fn();
    reader.onConsent(listener);
    reader.start();
    reader.start();

    expect(listener.mock.calls.map(([consent]) => consent.gppString)).toEqual([
      'synthetic-gpp-first',
      'synthetic-gpp-second',
    ]);
  });

  it('does not call a listener before any ready reading', () => {
    const reader = createGppReader(target);
    reader.start();
    const listener = vi.fn();
    reader.onConsent(listener);
    expect(listener).not.toHaveBeenCalled();
  });

  it('announces a CMP that installs after the reader starts', () => {
    const reader = createGppReader(target);
    const listener = vi.fn();
    reader.onConsent(listener);
    reader.start();
    target.__gpp = cmp(ready('synthetic-late-gpp')).api;
    expect(listener).toHaveBeenCalledWith({
      gppString: 'synthetic-late-gpp',
      applicableSections: [7],
    });
  });

  it('does not notify listeners when the CMP stops answering', () => {
    target.__gpp = cmp(ready('synthetic-gpp-opt-out')).api;
    const reader = createGppReader(target);
    const listener = vi.fn();
    reader.onConsent(listener);
    reader.start();
    target.__gpp = vi.fn(() => {
      throw new Error('synthetic CMP failure');
    });
    reader.discover(true);

    expect(listener).toHaveBeenCalledExactlyOnceWith({
      gppString: 'synthetic-gpp-opt-out',
      applicableSections: [7],
    });
  });

  it('starts and discovers without throwing when the __gpp accessor throws', () => {
    Object.defineProperty(target, '__gpp', {
      configurable: true,
      get() {
        throw new Error('synthetic unreadable accessor');
      },
    });
    const reader = createGppReader(target);
    expect(() => reader.start()).not.toThrow();
    expect(() => reader.discover(true)).not.toThrow();
  });
});
