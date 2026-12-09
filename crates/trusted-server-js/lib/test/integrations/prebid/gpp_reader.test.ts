import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import type { GppApi, GppWindow } from '../../../src/shared/gpp_capture';
import { createGppReader } from '../../../src/integrations/prebid/gpp_reader';
import { cmp, ready } from '../../helpers/gpp_cmp';

describe('GPP reader', () => {
  const target = window as GppWindow;

  beforeEach(() => {
    delete target.__gpp;
  });

  afterEach(() => {
    delete target.__gpp;
  });

  it('replays the current reading to late listeners and forwards changes', () => {
    const vendor = cmp(ready('synthetic-gpp-allow'));
    target.__gpp = vendor.api;
    const reader = createGppReader(target);
    reader.start();

    const first = vi.fn();
    const second = vi.fn();
    reader.onConsent(first);
    reader.onConsent(second);
    expect(first).toHaveBeenCalledExactlyOnceWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [7],
    });
    expect(second).toHaveBeenCalledOnce();

    vendor.change(ready('synthetic-gpp-opt-out', [7, 8]));
    expect(first).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-opt-out',
      applicableSections: [7, 8],
    });
    expect(second).toHaveBeenCalledTimes(2);
  });

  it('delivers every synchronous startup reading to listeners added before start', () => {
    let state = ready('synthetic-gpp-first');
    target.__gpp = ((command, callback) => {
      if (command === 'ping') callback(state, true);
      else if (command === 'addEventListener') {
        callback({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
        state = ready('synthetic-gpp-second');
        callback({ eventName: 'sectionChange', listenerId: 1 }, true);
      }
    }) as GppApi;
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

  it('keeps the last reading when the CMP stops answering', () => {
    target.__gpp = cmp(ready('synthetic-gpp-opt-out')).api;
    const reader = createGppReader(target);
    reader.start();
    target.__gpp = vi.fn(() => {
      throw new Error('synthetic CMP failure');
    });
    reader.discover(true);

    const late = vi.fn();
    reader.onConsent(late);
    expect(late).toHaveBeenCalledExactlyOnceWith({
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
