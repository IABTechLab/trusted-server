import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

const CONTEXT_PROVIDERS_KEY = Symbol.for('trusted-server.contextProviders');
const sharedGlobal = globalThis as typeof globalThis & {
  [CONTEXT_PROVIDERS_KEY]?: unknown;
};

describe('context provider registry', () => {
  beforeEach(() => {
    delete sharedGlobal[CONTEXT_PROVIDERS_KEY];
    vi.resetModules();
  });

  afterEach(() => {
    delete sharedGlobal[CONTEXT_PROVIDERS_KEY];
  });

  it('returns empty context when no providers registered', async () => {
    const { collectContext } = await import('../../src/core/context');
    expect(collectContext()).toEqual({});
  });

  it('merges distinct keys and uses the later provider on collision', async () => {
    const { registerContextProvider, collectContext } = await import('../../src/core/context');
    registerContextProvider('a', () => ({ a: 1, key: 'first' }));
    registerContextProvider('b', () => ({ b: 2, key: 'second' }));
    expect(collectContext()).toEqual({ a: 1, b: 2, key: 'second' });
  });

  it('skips providers that return undefined or throw', async () => {
    const { registerContextProvider, collectContext } = await import('../../src/core/context');
    registerContextProvider('kept', () => ({ kept: true }));
    registerContextProvider('noop', () => undefined);
    expect(collectContext(), 'undefined provider').toEqual({ kept: true });

    registerContextProvider('boom', () => {
      throw new Error('boom');
    });
    registerContextProvider('survivor', () => ({ survived: true }));
    expect(collectContext(), 'throwing provider').toEqual({ kept: true, survived: true });
  });

  it('shares providers between separately loaded module instances', async () => {
    const first = await import('../../src/core/context');
    first.registerContextProvider('first', () => ({ a: 1 }));

    vi.resetModules();
    const second = await import('../../src/core/context');
    expect(second.collectContext()).toEqual({ a: 1 });
    second.registerContextProvider('second', () => ({ b: 2 }));
    expect(first.collectContext()).toEqual({ a: 1, b: 2 });
  });

  it('re-registration with same id replaces previous provider', async () => {
    const { registerContextProvider, collectContext } = await import('../../src/core/context');
    registerContextProvider('dup', () => ({ v: 1 }));
    registerContextProvider('dup', () => ({ v: 2 }));
    expect(collectContext()).toEqual({ v: 2 });
  });
});
