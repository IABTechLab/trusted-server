import { describe, it, expect, vi } from 'vitest';

import { createMutationScheduler } from '../../src/shared/scheduler';

describe('shared/scheduler', () => {
  it('processes unique elements per batch and allows them to be scheduled again', async () => {
    const perform = vi.fn();
    const schedule = createMutationScheduler(perform);
    const first = document.createElement('span');
    const second = document.createElement('span');

    schedule(first);
    schedule(second);
    schedule(first);
    await Promise.resolve();
    expect(perform.mock.calls, 'first batch').toEqual([[first], [second]]);

    schedule(first);
    await Promise.resolve();
    expect(perform.mock.calls, 'second batch').toEqual([[first], [second], [first]]);
  });
});
