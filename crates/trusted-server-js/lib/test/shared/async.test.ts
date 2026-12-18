import { afterEach, describe, expect, it, vi } from 'vitest';

import { delay, queueTask } from '../../src/shared/async';

describe('shared/async', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it('queues a microtask without invoking the callback synchronously', async () => {
    const enqueue = vi.spyOn(globalThis, 'queueMicrotask');
    const callback = vi.fn();

    queueTask(callback);

    expect(enqueue).toHaveBeenCalledWith(callback);
    expect(callback).not.toHaveBeenCalled();
    await Promise.resolve();
    expect(callback).toHaveBeenCalledOnce();
  });

  it('falls back to a timer without queueMicrotask and honors the delay boundary', async () => {
    vi.useFakeTimers();
    vi.stubGlobal('queueMicrotask', undefined);
    const callback = vi.fn();
    const resolver = vi.fn();

    queueTask(callback);
    const promise = delay(50).then(resolver);
    await Promise.resolve();
    expect(callback).not.toHaveBeenCalled();
    expect(resolver).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(0);
    expect(callback).toHaveBeenCalledOnce();
    expect(resolver).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(49);
    expect(resolver).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    await promise;
    expect(resolver).toHaveBeenCalledOnce();
  });
});
