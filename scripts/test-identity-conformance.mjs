#!/usr/bin/env node

import { spawnSync } from 'node:child_process'

export function runSuite(adapter, run = runCargo) {
  if (adapter === 'cloudflare' || adapter === 'spin') {
    throw new Error(`${adapter} identity runner is not available yet`)
  }
  if (adapter !== 'fastly' && adapter !== 'axum')
    throw new Error(`Unknown adapter: ${adapter}`)
  const testName = `identity_conformance::identity_conformance_${adapter}`
  const args = [`test-${adapter}`, testName, '--locked']
  const listed = run([...args, '--', '--list'])
  if (!listed.stdout.split(/\r?\n/).includes(`${testName}: test`)) {
    throw new Error(`Missing required conformance test: ${testName}`)
  }
  const result = run([...args, '--', '--exact', '--nocapture'])
  if (!/test result: ok\. 1 passed; 0 failed;/.test(result.stdout)) {
    throw new Error('Required conformance test did not execute successfully')
  }
  return result.stdout
}

function runCargo(args) {
  const result = spawnSync('cargo', args, {
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
  })
  if (result.error) throw result.error
  if (result.status !== 0) {
    throw new Error(result.stderr || result.stdout || 'Identity suite failed')
  }
  process.stderr.write(result.stderr)
  return result
}

// Node resolves the entry module to its real path, so comparing it with
// process.argv[1] skips the suite when started through a symlink.
if (import.meta.main) {
  try {
    process.stdout.write(runSuite(process.argv[2] ?? 'fastly'))
  } catch (error) {
    process.stderr.write(`${error.message}\n`)
    process.exitCode = 1
  }
}
