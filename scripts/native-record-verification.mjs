import assert from 'node:assert/strict'

// Keep Docker delivery/log observation inside the caller's existing deadline.
export function observationTimeout(deadline, cap, message, now) {
  if (deadline === undefined) return cap
  const remaining = Math.ceil(deadline - (now ?? performance.now()))
  assert(remaining > 0, message)
  return Math.min(cap, remaining)
}

export function containsIdentityUid(value, source, uid) {
  return value.ids?.[source]?.uid === uid
}

// These are application records from the isolated process, not proxy events.
export function assertAfterResponseCompletion(text) {
  const lines = text.split(/\r?\n/)
  const records = lines.map((line, index) => {
    const match = line.match(/^\S+\s+INFO\s+\[([^\]]+)\]\s+(.*)$/)
    return match ? { index, line, target: match[1], message: match[2] } : null
  })
  const lifecycle = (record, phase) =>
    record?.target === 'edgezero::native' &&
    record.message.split(/\s+/).includes('event=lifecycle') &&
    record.message.split(/\s+/).includes(`phase=${phase}`)
  const draining = records.find((record) => lifecycle(record, 'draining'))
  const stopped = records.find((record) => lifecycle(record, 'stopped'))
  assert(
    draining && stopped && draining.index < stopped.index,
    'after-response application must report INFO draining before stopped'
  )
  const written = records.find(
    (record) =>
      record?.target === 'trusted_server_core::ec::after_response' &&
      /^After-response lookups: write outcome=written conflicts=\d+$/.test(
        record.message
      ) &&
      draining.index < record.index &&
      record.index < stopped.index
  )
  assert(
    written,
    'after-response application must report INFO written completion during drain'
  )
  const retained = (record) => ({ index: record.index, line: record.line })
  return {
    draining: retained(draining),
    written: retained(written),
    stopped: retained(stopped),
  }
}

// Both real scenarios use this verifier; after-response is selected by the
// retained write, rather than a display label or an optional caller flag.
export async function verifyAfterExit(app, held, put, io) {
  const current = await io.state(app)
  assert(!current.Running, 'record proof must follow process exit')
  assert.equal(current.ExitCode, 0, 'record proof requires normal exit')
  assert(
    held?.item && put?.item,
    'record proof requires the held and verified payloads'
  )
  assert.deepEqual(
    held.item,
    put.item,
    'drain must commit the selected held native payload and generation'
  )
  const row = await io.getNative(io.nativeKey(put.item))
  assert.deepEqual(
    row,
    put.item,
    'post-exit record must match the acknowledged write and generation'
  )
  if (held.afterResponse) {
    const completion = assertAfterResponseCompletion(await io.logs(app))
    io.event('after-response-application-completion-observed', {
      label: app.label,
      ...completion,
    })
  }
  io.event('record-verified-after-exit', {
    label: app.label,
    key: put.key,
    generation: row.generation.N,
    item: structuredClone(row),
  })
  return row
}
