import { vi } from 'vitest';

import type { GppApi } from '../../src/shared/gpp_capture';

export type Callback = Parameters<GppApi>[1];
export const ready = (gppString = 'synthetic-gpp-allow', applicableSections = [7]) => ({
  gppVersion: '1.1',
  cmpStatus: 'loaded',
  signalStatus: 'ready',
  gppString,
  applicableSections,
});

/** US National core with no refusals unless overridden. */
export function usnatCore(overrides: Record<string, unknown> = {}) {
  return {
    Version: 2,
    SharingNotice: 1,
    SaleOptOutNotice: 1,
    SharingOptOutNotice: 1,
    TargetedAdvertisingOptOutNotice: 1,
    SaleOptOut: 2,
    SharingOptOut: 2,
    TargetedAdvertisingOptOut: 2,
    KnownChildSensitiveDataConsents: [0, 0, 0],
    ...overrides,
  };
}

/** US National core and GPC subsections as returned by a CMP. */
export function usnat(overrides: Record<string, unknown> = {}) {
  return [usnatCore(overrides), { SubsectionType: 1, Gpc: false }];
}

/** A ready CMP that changes its reading during listener registration. */
export function startupCmp(
  first: Record<string, unknown>,
  second: Record<string, unknown>
): GppApi {
  const vendor = cmp(first);
  return (command, callback, parameter) => {
    const result = vendor.api(command, callback, parameter);
    if (command === 'addEventListener') vendor.change(second);
    return result;
  };
}

export function cmp(initial: Record<string, unknown> = ready()) {
  let state = initial;
  let nextId = 1;
  const listeners = new Map<number, Callback>();
  const api: GppApi = vi.fn((command, callback, parameter) => {
    if (command === 'ping') callback(state, true);
    else if (command === 'addEventListener') {
      const id = nextId++;
      listeners.set(id, callback);
      callback(
        { eventName: 'listenerRegistered', listenerId: id, data: true, pingData: state },
        true
      );
    } else if (command === 'removeEventListener') {
      callback(listeners.delete(parameter!), true);
    } else callback(undefined, false);
  });
  return {
    api,
    listeners,
    change(next: Record<string, unknown>, eventName = 'sectionChange') {
      state = next;
      for (const [id, callback] of listeners) {
        callback({ eventName, listenerId: id, pingData: state }, true);
      }
    },
  };
}
