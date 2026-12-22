import assert from 'node:assert/strict'
import {
  mkdtempSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
  copyFileSync,
  rmSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { spawnSync } from 'node:child_process'
import test from 'node:test'

const root = resolve(import.meta.dirname, '..')

function fixture(t, version = '4.83.0', pin = 'wrangler 4.83.0\n') {
  const directory = mkdtempSync(join(tmpdir(), 'cloudflare-pin-test-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const repository = join(directory, 'repository')
  const bin = join(directory, 'bin')
  mkdirSync(join(repository, 'scripts'), { recursive: true })
  mkdirSync(
    join(repository, 'crates/trusted-server-adapter-cloudflare/build'),
    { recursive: true }
  )
  mkdirSync(join(repository, 'crates/trusted-server-adapter-spin'), {
    recursive: true,
  })
  writeFileSync(join(repository, 'crates/trusted-server-adapter-spin/spin.toml'), '')
  mkdirSync(bin)
  for (const file of ['smoke-cloudflare.sh', 'smoke-common.sh']) {
    copyFileSync(join(root, 'scripts', file), join(repository, 'scripts', file))
  }
  writeFileSync(join(repository, '.tool-versions'), pin)
  writeFileSync(join(repository, 'edgezero.toml'), '')
  for (const file of ['build/index.js', 'wrangler.toml', 'wrangler.ci.toml']) {
    writeFileSync(
      join(repository, 'crates/trusted-server-adapter-cloudflare', file),
      ''
    )
  }
  // Avoid listeners/builds; retain the real CLI and KV handoff in the entry point.
  writeFileSync(
    join(repository, 'scripts/smoke-common.sh'),
    readFileSync(join(repository, 'scripts/smoke-common.sh'), 'utf8') +
      '\nsmoke_start_origin() { SMOKE_ORIGIN_PID=""; }\n'
  )
  const executable = (name, source) =>
    writeFileSync(join(bin, name), '#!/usr/bin/env bash\nset -eu\n' + source, {
      mode: 0o755,
    })
  for (const name of ['cargo', 'curl', 'jq', 'pgrep'])
    executable(name, 'exit 99\n')
  // smoke_require_python runs `python3 -c` for its 3.11 floor; pass only that probe.
  executable('python3', 'if [ "$1" = -c ]; then exit 0; fi\nexit 99\n')
  executable(
    'wrangler',
    `
candidate="$PWD"
while [ ! -f "$candidate/.tool-versions" ] && [ "$candidate" != / ]; do candidate=$(dirname "$candidate"); done
test -f "$candidate/.tool-versions"
if [ "$1" = --version ]; then
  ${version === 'fails' ? 'exit 7' : `echo '${version}'`}
  exit 0
fi
candidate="$PWD"
while [ ! -f "$candidate/.tool-versions" ] && [ "$candidate" != / ]; do candidate=$(dirname "$candidate"); done
test -f "$candidate/.tool-versions"
test "$(awk '$1 == "wrangler" {print $2}' "$candidate/.tool-versions")" = 4.83.0
test "$(awk '$1 == "nodejs" {print $2}' "$candidate/.tool-versions")" = 24.20.0
if [ "$1" = kv ]; then echo reached-pinned-kv >&2; exit 42; fi
`
  )
  // `ts config init --app-config <path>` writes the template's Fastly storage
  // block, which the smoke removes for non-Fastly adapters.
  executable(
    'ts',
    `if [ "$1 $2" = "config init" ]; then printf '[ec.storage]\\nstore = "trusted_server_kv"\\n' > "$4"; fi
if [ "$1 $2" = "config push" ]; then wrangler check; fi
`
  )
  return () =>
    spawnSync('bash', [join(repository, 'scripts/smoke-cloudflare.sh')], {
      cwd: directory,
      encoding: 'utf8',
      env: {
        ...process.env,
        PATH: `${bin}:${process.env.PATH}`,
        TS_BIN: join(bin, 'ts'),
        // The smoke builds the Worker unless it is handed a prebuilt bundle.
        CLOUDFLARE_BUILD_PATH: join(
          repository,
          'crates/trusted-server-adapter-cloudflare/build'
        ),
        TMPDIR: directory,
      },
    })
}

for (const [name, version, pin, diagnostic] of [
  ['missing pin', '4.83.0', '', 'missing Wrangler pin'],
  ['wrong version', '4.82.0', 'wrangler 4.83.0\n', 'found 4.82.0'],
  ['malformed version', 'unknown', 'wrangler 4.83.0\n', 'found unknown'],
  [
    'failed executable',
    'fails',
    'wrangler 4.83.0\n',
    'could not run: wrangler --version',
  ],
]) {
  test(name, (t) => {
    const result = fixture(t, version, pin)()
    assert.equal(result.status, 1, result.stderr)
    assert.ok(result.stderr.includes(diagnostic), result.stderr)
  })
}

test('external invocation preserves tool selection through CLI and KV working directories', (t) => {
  const run = fixture(t, '4.83.0', 'wrangler 4.83.0\nnodejs 24.20.0\n')
  const result = run()
  assert.equal(result.status, 42, result.stderr)
  assert.match(result.stderr, /reached-pinned-kv/)
})

test('the shared CI installer reads its checkout pin from another directory', (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'cloudflare-ci-pin-test-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const repository = join(directory, 'repository with spaces')
  const bin = join(directory, 'bin')
  mkdirSync(join(repository, 'scripts'), { recursive: true })
  mkdirSync(bin)
  copyFileSync(
    join(root, 'scripts/install-wrangler.sh'),
    join(repository, 'scripts/install-wrangler.sh')
  )
  writeFileSync(
    join(bin, 'npm'),
    '#!/usr/bin/env bash\nprintf "%s\\n" "$*"\n',
    { mode: 0o755 }
  )
  // The caller directory has a different pin and must never select the version.
  writeFileSync(join(directory, '.tool-versions'), 'wrangler 9.99.0\n')
  for (const pin of ['4.83.0', '4.84.0', '']) {
    writeFileSync(
      join(repository, '.tool-versions'),
      pin ? `wrangler ${pin}\n` : ''
    )
    const result = spawnSync(
      'bash',
      [join(repository, 'scripts/install-wrangler.sh')],
      {
        cwd: directory,
        encoding: 'utf8',
        env: { ...process.env, PATH: `${bin}:${process.env.PATH}` },
        timeout: 10000,
      }
    )
    assert.equal(result.status, pin ? 0 : 1, result.stderr)
    assert.equal(
      result.stdout.trim(),
      pin ? `install --global wrangler@${pin}` : ''
    )
    if (!pin) assert.match(result.stderr, /missing Wrangler pin/)
  }
})

test('all CI Wrangler callers use the shared installer from an absolute workspace path', (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'cloudflare-ci-callers-test-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const repository = join(directory, 'repository with spaces')
  mkdirSync(join(repository, 'scripts'), { recursive: true })
  copyFileSync(
    join(root, 'scripts/install-wrangler.sh'),
    join(repository, 'scripts/install-wrangler.sh')
  )
  const bin = join(directory, 'bin')
  mkdirSync(bin)
  writeFileSync(
    join(bin, 'npm'),
    '#!/usr/bin/env bash\nprintf "%s\\n" "$*"\n',
    { mode: 0o755 }
  )
  writeFileSync(join(repository, '.tool-versions'), 'wrangler 4.84.0\n')
  writeFileSync(join(directory, '.tool-versions'), 'wrangler 9.99.0\n')
  let installations = 0
  for (const [workflow, expected] of [
    ['health-startup-contract.yml', 1],
    ['integration-tests.yml', 2],
    ['worker-auction-deadlines.yml', 1],
  ]) {
    const source = readFileSync(
      join(root, '.github/workflows', workflow),
      'utf8'
    )
    const calls = source
      .split('\n')
      .map((line) => line.trim())
      .filter(
        (line) =>
          line === 'bash "$GITHUB_WORKSPACE/scripts/install-wrangler.sh"'
      )
    assert.equal(
      calls.length,
      expected,
      `${workflow} should use each shared installer caller`
    )
    assert.doesNotMatch(source, /npm install --global [^\n]*wrangler/)
    for (const call of calls) {
      installations++
      const result = spawnSync('bash', ['-eu', '-c', call], {
        cwd: directory,
        encoding: 'utf8',
        env: {
          ...process.env,
          PATH: `${bin}:${process.env.PATH}`,
          GITHUB_WORKSPACE: repository,
        },
        timeout: 10000,
      })
      assert.equal(result.status, 0, result.stderr)
      assert.equal(result.stdout.trim(), 'install --global wrangler@4.84.0')
    }
  }
  assert.equal(installations, 4)
})
