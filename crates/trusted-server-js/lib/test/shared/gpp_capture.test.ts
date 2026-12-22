import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { log } from '../../src/core/log';
import { GppConsentCapture, type GppApi, type GppWindow } from '../../src/shared/gpp_capture';
import { cmp, ready, type Callback } from '../helpers/gpp_cmp';

describe('GPP API capture', () => {
  const target = window as GppWindow;
  let capture: GppConsentCapture;
  let onConsent: ReturnType<typeof vi.fn>;
  let onUnavailable: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    delete target.__gpp;
    onConsent = vi.fn();
    onUnavailable = vi.fn();
    capture = new GppConsentCapture(target, onConsent, onUnavailable);
  });

  afterEach(() => {
    capture.stop();
    delete target.__gpp;
    vi.useRealTimers();
  });

  it('does not re-ping active capture for resource events but preserves explicit refresh', () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    capture.start();
    const attempts = vi.mocked(vendor.api).mock.calls.length;
    document.dispatchEvent(new Event('load'));
    document.dispatchEvent(new Event('DOMContentLoaded'));
    expect(vendor.api).toHaveBeenCalledTimes(attempts);
    capture.refresh();
    expect(vi.mocked(vendor.api).mock.calls.length).toBeGreaterThan(attempts);
  });

  it.each(['ping', 'subscription'])(
    'keeps replacement capture after the previous API throws during %s',
    (phase) => {
      const replacement = cmp(ready('synthetic-replacement-gpp'));
      target.__gpp = (command, callback) => {
        if (command === 'ping') {
          if (phase === 'ping') {
            target.__gpp = replacement.api;
            throw new Error('synthetic retired ping failure');
          }
          callback(ready(), true);
        } else if (command === 'addEventListener') {
          callback({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
          target.__gpp = replacement.api;
          throw new Error('synthetic retired subscription failure');
        }
      };
      capture.start();
      expect(onConsent).toHaveBeenLastCalledWith({
        gppString: 'synthetic-replacement-gpp',
        applicableSections: [7],
      });
      expect(
        onUnavailable,
        'a retired command cannot invalidate its replacement'
      ).not.toHaveBeenCalled();
      expect(replacement.listeners.size).toBe(1);
    }
  );

  it('keeps a listener accepted by the replacement while its forwarding stub unwinds', () => {
    const replacement = cmp(ready('synthetic-transferred-gpp'));
    target.__gpp = (command, callback) => {
      if (command === 'ping') callback(ready(), true);
      else if (command === 'addEventListener') {
        target.__gpp = replacement.api;
        replacement.api('addEventListener', callback);
        throw new Error('synthetic retired forwarding stub failure');
      }
    };
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-transferred-gpp',
      applicableSections: [7],
    });
    expect(
      onUnavailable,
      'an accepted transferred registration owns the reading'
    ).not.toHaveBeenCalled();
    expect(replacement.listeners.size).toBe(1);
    capture.stop();
    expect(replacement.listeners.size).toBe(0);
    expect(
      vi.mocked(replacement.api).mock.calls.filter(([command]) => command === 'removeEventListener')
    ).toHaveLength(1);
  });

  it('warns once per failed API across lifecycle retries and A-to-B-to-A replacement', () => {
    const warning = vi.spyOn(log, 'warn').mockImplementation(() => {});
    const first = vi.fn(() => {
      throw new Error('synthetic first CMP unavailable');
    });
    const second = vi.fn(() => {
      throw new Error('synthetic second CMP unavailable');
    });
    try {
      target.__gpp = first;
      capture.start();
      capture.discover(true);
      capture.discover(true);
      target.__gpp = second;
      target.__gpp = first;
      capture.discover(true);
      expect(first).toHaveBeenCalledTimes(5);
      expect(second).toHaveBeenCalledOnce();
      expect(warning).toHaveBeenCalledTimes(2);
    } finally {
      warning.mockRestore();
    }
  });

  it('uses callback ping and listener registration rather than unsupported getGPPData', () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [7],
    });
    expect(vendor.listeners.size).toBe(1);
    expect(vi.mocked(vendor.api).mock.calls.map(([command]) => command)).not.toContain(
      'getGPPData'
    );
  });

  it('captures an API published long after the old startup retry without polling', () => {
    vi.useFakeTimers();
    capture.start();
    vi.advanceTimersByTime(60_000);
    expect(onConsent).not.toHaveBeenCalled();
    const vendor = cmp();
    target.__gpp = vendor.api;
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [7],
    });
    expect(vi.getTimerCount()).toBe(0);
  });

  it('does not publish a grant when the event subscription failed', () => {
    target.__gpp = (command, callback) => {
      if (command === 'addEventListener') callback(undefined, false);
      if (command === 'ping') callback(ready(), true);
    };
    capture.start();
    expect(onConsent).not.toHaveBeenCalled();
    expect(onUnavailable).toHaveBeenCalled();
  });

  it('requires the registration data flag, not just a successful command', () => {
    target.__gpp = (command, callback) => {
      if (command === 'addEventListener')
        callback({ eventName: 'listenerRegistered', listenerId: 0, data: false }, true);
      if (command === 'ping') callback(ready(), true);
    };
    capture.start();
    expect(onConsent).not.toHaveBeenCalled();
    expect(onUnavailable).toHaveBeenCalled();
  });

  it('preserves the window receiver when invoking the publisher API', () => {
    const vendor = cmp();
    const receivers: unknown[] = [];
    target.__gpp = function (this: unknown, ...args) {
      receivers.push(this);
      vendor.api(...args);
    };
    capture.start();
    capture.stop();
    expect(receivers.length).toBeGreaterThan(0);
    expect(receivers.every((receiver) => receiver === window)).toBe(true);
  });

  it('reports a not-applicable section list as a decision that no section applies', () => {
    const vendor = cmp(ready('DBABMA~-1', [-1]));
    target.__gpp = vendor.api;
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'DBABMA~-1',
      applicableSections: [-1],
    });
    expect(onUnavailable).not.toHaveBeenCalled();
  });

  it('waits for real readiness rather than accepting an unready snapshot', () => {
    const vendor = cmp({ ...ready(), signalStatus: 'not ready' });
    target.__gpp = vendor.api;
    capture.start();
    expect(onConsent).not.toHaveBeenCalled();
    expect(onUnavailable).not.toHaveBeenCalled();
    vendor.change(ready(), 'signalStatus');
    expect(onConsent).toHaveBeenCalledWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [7],
    });
    expect(onUnavailable).not.toHaveBeenCalled();
  });

  it('captures same-tab restrictive changes without focus or reload', () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    capture.start();
    vendor.change(ready('synthetic-gpp-opt-out', [7, 22]));
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-opt-out',
      applicableSections: [7, 22],
    });
  });

  it('reports unavailable state instead of keeping an earlier permissive snapshot', () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    capture.start();
    onConsent.mockClear();
    onUnavailable.mockClear();
    vendor.change(ready('', []));
    expect(onUnavailable).toHaveBeenCalledOnce();
    expect(onConsent).not.toHaveBeenCalled();
  });

  it('keeps the last decision when a ready CMP transitions to not ready', () => {
    const vendor = cmp();
    target.__gpp = vendor.api;
    capture.start();
    onConsent.mockClear();
    onUnavailable.mockClear();
    vendor.change({ ...ready(), signalStatus: 'not ready' });
    expect(onConsent).not.toHaveBeenCalled();
    expect(onUnavailable).not.toHaveBeenCalled();
  });

  it.each([
    { ...ready(), gppString: '' },
    { ...ready(), gppString: 'synthetic-grant; Path=/' },
    { ...ready(), gppString: 'synthetic-grant\n' },
  ])('does not accept malformed API consent data: %j', (state) => {
    target.__gpp = cmp(state).api;
    capture.start();
    expect(onConsent).not.toHaveBeenCalled();
    expect(onUnavailable).toHaveBeenCalled();
  });

  it.each([
    { ...ready(), applicableSections: [70000] },
    { ...ready(), applicableSections: ['7'] },
    { ...ready(), applicableSections: [7.5] },
    { ...ready(), applicableSections: [] },
    { ...ready(), applicableSections: [-2] },
    { ...ready(), applicableSections: undefined },
  ])('keeps a valid string without unusable sections: %j', (state) => {
    target.__gpp = cmp(state).api;
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: state.gppString,
      applicableSections: [],
    });
    expect(onUnavailable).not.toHaveBeenCalled();
  });

  it('accepts the 0 applicableSections value a stub or loading CMP reports', () => {
    target.__gpp = cmp(ready('synthetic-gpp-allow', [0])).api;
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [0],
    });
    expect(onUnavailable).not.toHaveBeenCalled();
  });

  it('transfers a queued stub subscription without registering twice', () => {
    const queued: Array<[string, Callback, number | undefined]> = [];
    target.__gpp = (command, callback, parameter) => queued.push([command, callback, parameter]);
    capture.start();
    const vendor = cmp();
    target.__gpp = vendor.api;
    for (const [command, callback, parameter] of queued) vendor.api(command, callback, parameter);
    expect(vendor.listeners.size).toBe(1);
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [7],
    });
  });

  it('handles the synchronous acknowledgment in the published 1.1 stub without granting from it', () => {
    target.__gpp = (command) => {
      if (command === 'ping') return { ...ready(), cmpStatus: 'stub' };
      if (command === 'addEventListener')
        return { eventName: 'listenerRegistered', listenerId: 1, data: true };
    };
    capture.start();
    expect(onConsent).not.toHaveBeenCalled();
    expect(onUnavailable).not.toHaveBeenCalled();
    target.__gpp = cmp().api;
    expect(onConsent).toHaveBeenCalled();
    expect(onUnavailable).not.toHaveBeenCalled();
  });

  it('waits without reporting unavailable while listener registration is pending', () => {
    let listener: Callback | undefined;
    target.__gpp = (command, callback) => {
      if (command === 'ping') callback(ready(), true);
      if (command === 'addEventListener') listener = callback;
    };
    capture.start();
    expect(onConsent).not.toHaveBeenCalled();
    expect(onUnavailable).not.toHaveBeenCalled();
    listener!({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
    expect(onConsent).toHaveBeenCalledOnce();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [7],
    });
    expect(onUnavailable).not.toHaveBeenCalled();
  });

  it('hands off a pending stub subscription to the real CMP without reporting unavailable', () => {
    const queued: Array<[string, Callback, number | undefined]> = [];
    target.__gpp = (command, callback, parameter) => {
      if (command === 'ping') {
        callback({ ...ready(), cmpStatus: 'stub', signalStatus: 'not ready' }, true);
      } else {
        queued.push([command, callback, parameter]);
      }
    };
    capture.start();
    const vendor = cmp();
    target.__gpp = vendor.api;
    for (const [command, callback, parameter] of queued) vendor.api(command, callback, parameter);
    expect(onUnavailable).not.toHaveBeenCalled();
    expect(vendor.listeners.size).toBe(1);
    expect(onConsent).toHaveBeenCalledOnce();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [7],
    });
  });

  it.each(['stub', 'loading', 'error'] as const)(
    'waits without reporting unavailable when GPP 1.0 cmpStatus is %s',
    (initialStatus) => {
      let cmpStatus: string = initialStatus;
      let listener: Callback | undefined;
      const getGppData = vi.fn(() => ({
        gppString: 'synthetic-legacy-gpp',
        applicableSections: [7],
      }));
      target.__gpp = (command, callback) => {
        if (command === 'ping') return { gppVersion: '1.0', cmpStatus };
        if (command === 'getGPPData') return getGppData();
        if (command === 'addEventListener') {
          listener = callback;
          return { eventName: 'listenerRegistered', listenerId: 1, data: true };
        }
      };
      capture.start();
      expect(onConsent).not.toHaveBeenCalled();
      expect(onUnavailable).not.toHaveBeenCalled();
      expect(getGppData).not.toHaveBeenCalled();
      cmpStatus = 'loaded';
      listener!({ eventName: 'cmpStatus' });
      expect(onConsent).toHaveBeenCalledOnce();
      expect(onConsent).toHaveBeenLastCalledWith({
        gppString: 'synthetic-legacy-gpp',
        applicableSections: [7],
      });
      expect(onUnavailable).not.toHaveBeenCalled();
    }
  );

  it('uses synchronous API 1.0 getGPPData only after discovering that version', () => {
    let state = { gppString: 'synthetic-legacy-gpp', applicableSections: [7] };
    let listener: Callback | undefined;
    target.__gpp = (command, callback) => {
      if (command === 'ping') return { gppVersion: '1.0', cmpStatus: 'loaded' };
      if (command === 'getGPPData') return state;
      if (command === 'addEventListener') {
        listener = callback;
        return { eventName: 'listenerRegistered', listenerId: 1, data: true };
      }
    };
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith(state);
    state = { gppString: 'synthetic-legacy-opt-out', applicableSections: [7] };
    listener!({ eventName: 'sectionChange' });
    expect(onConsent).toHaveBeenLastCalledWith(state);
  });

  it('passes the CMP parsed sections through with a ready 1.1 reading', () => {
    const parsedSections = {
      usnat: [{ SaleOptOut: 1 }, { SubsectionType: 1, Gpc: false }],
    };
    const vendor = cmp({ ...ready('synthetic-gpp-opt-out'), parsedSections });
    target.__gpp = vendor.api;
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-opt-out',
      applicableSections: [7],
      parsedSections,
    });
  });

  it.each([
    ['an array', [{ SaleOptOut: 1 }]],
    ['a string', 'usnat'],
    ['null', null],
  ])('omits parsed sections that are %s', (_name, parsedSections) => {
    const vendor = cmp({ ...ready(), parsedSections });
    target.__gpp = vendor.api;
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-allow',
      applicableSections: [7],
    });
  });

  it('reports the string when reading parsed sections throws', () => {
    const state = Object.defineProperty({ ...ready('synthetic-gpp-string') }, 'parsedSections', {
      enumerable: true,
      get() {
        throw new Error('synthetic decoding failure');
      },
    });
    target.__gpp = cmp(state).api;
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-string',
      applicableSections: [7],
    });
  });

  it('drops a reading superseded while its parsed sections are read', () => {
    let listener: Callback | undefined;
    let state: Record<string, unknown> = ready('synthetic-gpp-refused');
    let nested = false;
    const allowed = Object.defineProperty({ ...ready('synthetic-gpp-allowed') }, 'parsedSections', {
      enumerable: true,
      get() {
        // The CMP records a newer choice while the older reading is read.
        if (!nested) {
          nested = true;
          state = ready('synthetic-gpp-refused');
          listener!({ eventName: 'sectionChange', listenerId: 1 }, true);
        }
        return {};
      },
    });
    target.__gpp = (command, callback) => {
      if (command === 'ping') callback(state, true);
      else if (command === 'addEventListener') {
        listener = callback;
        callback({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
      }
    };
    capture.start();
    state = allowed;
    listener!({ eventName: 'sectionChange', listenerId: 1 }, true);

    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-refused',
      applicableSections: [7],
    });
    expect(onConsent.mock.calls.map(([consent]) => consent.gppString)).not.toContain(
      'synthetic-gpp-allowed'
    );
  });

  it('reads an existing accessor once at start when it will not be wrapped', () => {
    const vendor = cmp(ready('synthetic-gpp-once'));
    let reads = 0;
    Object.defineProperty(target, '__gpp', {
      configurable: true,
      get() {
        reads++;
        return vendor.api;
      },
    });
    capture.start();
    expect(reads).toBe(1);
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-once',
      applicableSections: [7],
    });
  });

  it('reports the string when parsed sections fail validation', () => {
    const revocable = Proxy.revocable([], {});
    revocable.revoke();
    target.__gpp = cmp({ ...ready('synthetic-gpp-string'), parsedSections: revocable.proxy }).api;
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-gpp-string',
      applicableSections: [7],
    });
  });

  it('starts without changing an inherited __gpp accessor that throws', () => {
    const prototype = Object.getPrototypeOf(target) as object;
    const inherited = Object.getOwnPropertyDescriptor(prototype, '__gpp');
    Object.defineProperty(prototype, '__gpp', {
      configurable: true,
      get() {
        throw new Error('synthetic unreadable inherited accessor');
      },
    });
    try {
      expect(() => capture.start()).not.toThrow();
      expect(Object.getOwnPropertyDescriptor(target, '__gpp')).toBeUndefined();
      expect(onUnavailable).not.toHaveBeenCalled();
    } finally {
      if (inherited) Object.defineProperty(prototype, '__gpp', inherited);
      else delete (prototype as { __gpp?: unknown }).__gpp;
    }
  });

  it('treats an unreadable __gpp accessor as no change, including on lifecycle events', () => {
    target.__gpp = cmp(ready('synthetic-gpp-before')).api;
    capture.start();
    Object.defineProperty(target, '__gpp', {
      configurable: true,
      get() {
        throw new Error('synthetic unreadable accessor');
      },
    });
    expect(() => capture.discover(true)).not.toThrow();
    expect(() => capture.refresh()).not.toThrow();
    expect(() => document.dispatchEvent(new Event('DOMContentLoaded'))).not.toThrow();
    expect(onUnavailable).not.toHaveBeenCalled();
    expect(onConsent).toHaveBeenCalledOnce();
  });

  it('keeps answering for the captured API while the __gpp accessor throws', () => {
    target.__gpp = cmp().api;
    capture.start();
    Object.defineProperty(target, '__gpp', {
      configurable: true,
      get() {
        throw new Error('synthetic unreadable accessor');
      },
    });

    expect(() => capture.hasApi(), 'should not throw from an unreadable accessor').not.toThrow();
    expect(capture.hasApi(), 'should keep answering for the captured API').toBe(true);
  });

  it('reports no API when an accessor that throws hid every API', () => {
    Object.defineProperty(target, '__gpp', {
      configurable: true,
      get() {
        throw new Error('synthetic unreadable accessor');
      },
    });
    capture.start();

    expect(capture.hasApi(), 'should report no API without a captured one').toBe(false);
  });

  it('passes the CMP parsed sections through from API 1.0 getGPPData', () => {
    const parsedSections = { usca: { SaleOptOut: 1 } };
    target.__gpp = (command, callback) => {
      if (command === 'ping') return { gppVersion: '1.0', cmpStatus: 'loaded' };
      if (command === 'getGPPData') {
        return { gppString: 'synthetic-legacy-gpp', applicableSections: [8], parsedSections };
      }
      if (command === 'addEventListener') {
        callback({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
      }
    };
    capture.start();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-legacy-gpp',
      applicableSections: [8],
      parsedSections,
    });
  });

  it('discards an older ping callback after a newer decision event', () => {
    const pending: Callback[] = [];
    let listener: Callback | undefined;
    target.__gpp = (command, callback) => {
      if (command === 'ping') pending.push(callback);
      if (command === 'addEventListener') {
        listener = callback;
        callback({ eventName: 'listenerRegistered', listenerId: 1, data: true }, true);
      }
    };
    capture.start();
    pending[0](ready(), true);
    const obsolete = pending[1];
    listener!({ eventName: 'sectionChange' }, true);
    pending[2](ready('synthetic-current-opt-out'), true);
    obsolete(ready('synthetic-obsolete-allow'), true);
    expect(onConsent).toHaveBeenCalledOnce();
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-current-opt-out',
      applicableSections: [7],
    });
  });

  it('removes the old listener when an installed CMP API is replaced', () => {
    const old = cmp();
    const next = cmp(ready('synthetic-current-gpp'));
    target.__gpp = old.api;
    capture.start();
    target.__gpp = next.api;
    expect(old.listeners.size).toBe(0);
    expect(next.listeners.size).toBe(1);
    expect(onConsent).toHaveBeenLastCalledWith({
      gppString: 'synthetic-current-gpp',
      applicableSections: [7],
    });
    old.change(ready('synthetic-stale-gpp'));
    expect(onConsent).not.toHaveBeenLastCalledWith({
      gppString: 'synthetic-stale-gpp',
      applicableSections: [7],
    });
  });

  it('keeps the publisher API identity and descriptor semantics after disposal', () => {
    const vendor = cmp();
    capture.start();
    target.__gpp = vendor.api;
    capture.stop();
    expect(vendor.listeners.size).toBe(0);
    expect(target.__gpp).toBe(vendor.api);
    expect(Object.getOwnPropertyDescriptor(target, '__gpp')).toMatchObject({
      value: vendor.api,
      writable: true,
      configurable: true,
      enumerable: true,
    });
  });

  it('observes SDK replacement through a custom accessor at resource completion', () => {
    let published: GppApi | undefined = undefined;
    const getter = () => published;
    Object.defineProperty(target, '__gpp', { configurable: true, get: getter });
    capture.start();
    published = cmp().api;
    document.dispatchEvent(new Event('load'));
    expect(onConsent).toHaveBeenCalled();
    expect(Object.getOwnPropertyDescriptor(target, '__gpp')?.get).toBe(getter);
  });

  it('leaves a publisher custom accessor intact', () => {
    const vendor = cmp();
    const getter = () => vendor.api;
    Object.defineProperty(target, '__gpp', { configurable: true, get: getter });
    capture.start();
    expect(Object.getOwnPropertyDescriptor(target, '__gpp')?.get).toBe(getter);
    expect(onConsent).toHaveBeenCalled();
    capture.stop();
    expect(Object.getOwnPropertyDescriptor(target, '__gpp')?.get).toBe(getter);
  });
});
