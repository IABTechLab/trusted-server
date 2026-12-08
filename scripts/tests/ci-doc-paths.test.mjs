import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import path from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

// End-to-end workflows whose `pull_request.paths` filter skips documentation.
const filteredWorkflows = [
  'integration-tests.yml',
  'health-startup-contract.yml',
  'worker-auction-deadlines.yml',
  'stock-celld-records.yml',
]

const skippedDirectories = new Set(['target', 'node_modules'])

function* rustFiles(directory) {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      if (!skippedDirectories.has(entry.name)) {
        yield* rustFiles(path.join(directory, entry.name))
      }
    } else if (entry.name.endsWith('.rs')) {
      yield path.join(directory, entry.name)
    }
  }
}

// Repo-relative paths of every file that Rust embeds through a string literal.
// Non-literal arguments such as `concat!(env!("OUT_DIR"), ...)` are ignored.
function includedFiles() {
  const pattern = /include_(?:str|bytes)!\s*\(\s*"([^"]+)"\s*,?\s*\)/g
  const included = new Map()
  for (const file of rustFiles(path.join(root, 'crates'))) {
    const source = readFileSync(file, 'utf8')
    for (const match of source.matchAll(pattern)) {
      const resolved = path.relative(
        root,
        path.resolve(path.dirname(file), match[1]),
      )
      const users = included.get(resolved) ?? []
      users.push(path.relative(root, file))
      included.set(resolved, users)
    }
  }
  return included
}

// Documentation the `pull_request.paths` filter skips: anything under `docs/`
// and Markdown files at the repository root.
function isSkippedDocumentation(repoPath) {
  const parts = repoPath.split(path.sep)
  return (
    parts[0] === 'docs' || (parts.length === 1 && repoPath.endsWith('.md'))
  )
}

function indentOf(line) {
  return line.length - line.trimStart().length
}

function unquote(value) {
  return value.replace(/^(["'])(.*)\1$/, '$2')
}

// Reads the `on.pull_request.paths` list with a line-based scan so the test
// needs no YAML dependency.
function pullRequestPaths(workflow) {
  const lines = readFileSync(
    path.join(root, '.github/workflows', workflow),
    'utf8',
  ).split(/\r?\n/)
  const significant = (line) => line.trim() !== '' && !line.trim().startsWith('#')

  const onIndex = lines.findIndex((line) => /^on\s*:\s*$/.test(line))
  assert.notEqual(onIndex, -1, `${workflow}: no top-level on: block found`)

  let pullRequestIndex = -1
  for (let i = onIndex + 1; i < lines.length; i += 1) {
    if (!significant(lines[i])) continue
    if (indentOf(lines[i]) === 0) break
    if (/^\s+pull_request\s*:\s*$/.test(lines[i])) {
      pullRequestIndex = i
      break
    }
  }
  assert.notEqual(
    pullRequestIndex,
    -1,
    `${workflow}: no pull_request: block found under on:`,
  )
  const triggerIndent = indentOf(lines[pullRequestIndex])

  let pathsIndex = -1
  for (let i = pullRequestIndex + 1; i < lines.length; i += 1) {
    if (!significant(lines[i])) continue
    if (indentOf(lines[i]) <= triggerIndent) break
    if (/^\s+paths\s*:\s*$/.test(lines[i])) {
      pathsIndex = i
      break
    }
  }
  assert.notEqual(
    pathsIndex,
    -1,
    `${workflow}: no paths: list found under on.pull_request`,
  )
  const pathsIndent = indentOf(lines[pathsIndex])

  const patterns = []
  for (let i = pathsIndex + 1; i < lines.length; i += 1) {
    if (!significant(lines[i])) continue
    const item = lines[i].match(/^(\s*)-\s+(.*?)\s*(?:#.*)?$/)
    if (!item || item[1].length < pathsIndent) break
    patterns.push(unquote(item[2]))
  }
  assert.ok(patterns.length > 0, `${workflow}: paths: list is empty`)
  return patterns
}

test('documentation read by include_str!/include_bytes! re-triggers filtered workflows', () => {
  const documentation = [...includedFiles()].filter(([repoPath]) =>
    isSkippedDocumentation(repoPath),
  )
  assert.ok(
    documentation.length > 0,
    'expected at least one documentation file embedded by Rust code; the scan is probably broken',
  )

  for (const workflow of filteredWorkflows) {
    const patterns = pullRequestPaths(workflow)
    for (const [repoPath, users] of documentation) {
      assert.ok(
        patterns.includes(repoPath),
        `${workflow}: pull_request.paths must re-include "${repoPath}" (embedded by ${users.join(', ')}); otherwise a change to it skips this workflow`,
      )
    }
  }
})
