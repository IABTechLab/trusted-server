import assert from 'node:assert/strict'
import { test } from 'node:test'
import { checkSequence, summary } from './measure-fastly.mjs'

const samples = Array.from({ length: 5 }, (_, index) => ({
  instance: 'guest',
  ordinal: index + 1,
  builds: 1,
}))

test('only uninterrupted publisher sequences prove reuse', () => {
  checkSequence(samples, true, new Set())
  checkSequence(samples.slice(0, 1), false, new Set())
  for (const change of [{ instance: 'other' }, { builds: 2 }, { ordinal: 4 }]) {
    assert.throws(() =>
      checkSequence(
        samples.with(1, { ...samples[1], ...change }),
        true,
        new Set()
      )
    )
  }
  assert.throws(() => checkSequence(samples.slice(1), true, new Set()))
  assert.throws(() => checkSequence(samples, true, new Set(['guest'])))
  for (const instance of ['', 'unavailable', undefined]) {
    assert.throws(() =>
      checkSequence([{ ...samples[0], instance }], false, new Set())
    )
  }
})

test('reports median and nearest-rank p95 for one cohort', () => {
  assert.deepEqual(summary(Array.from({ length: 30 }, (_, i) => 30 - i)), {
    n: 30,
    median: 15.5,
    p95: 29,
  })
})
