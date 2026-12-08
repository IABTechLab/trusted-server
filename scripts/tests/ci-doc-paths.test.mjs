import assert from 'node:assert/strict'
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const repoRoot = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '../..',
)

// End-to-end workflows that must be among those whose `pull_request.paths`
// filter skips documentation, so a broken parser cannot empty the checked list.
const knownFilteredWorkflows = [
  'integration-tests.yml',
  'health-startup-contract.yml',
  'worker-auction-deadlines.yml',
  'stock-celld-records.yml',
]

// Patterns that make a `pull_request.paths` filter skip documentation.
const documentationExclusions = ['!docs/**', '!*.md']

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

// A plain or raw (`r"..."`, `r#"..."#`, any number of `#`) string literal.
const literal = String.raw`(r(#*)"[\s\S]*?"\2|"(?:[^"\\]|\\.)*")`
const plainInclude = new RegExp(
  String.raw`\s*${literal}\s*,?\s*\)`,
  'y',
)
const manifestInclude = new RegExp(
  String.raw`\s*concat!\s*\(\s*env!\s*\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*${literal}\s*,?\s*\)\s*,?\s*\)`,
  'y',
)

function literalValue(text) {
  const raw = text.match(/^r(#*)"([\s\S]*)"\1$/)
  return raw ? raw[2] : text.slice(1, -1)
}

function crateDirectory(file, root) {
  let directory = path.dirname(file)
  while (!existsSync(path.join(directory, 'Cargo.toml'))) {
    const parent = path.dirname(directory)
    assert.ok(
      parent !== directory && directory.startsWith(root),
      `${file}: no Cargo.toml found in any ancestor directory`,
    )
    directory = parent
  }
  return directory
}

// Embedded paths found in one Rust source file, as absolute paths. Forms other
// than a literal or `concat!(env!("CARGO_MANIFEST_DIR"), <literal>)` (for
// example `env!("OUT_DIR")`) are ignored; an unparsable `CARGO_MANIFEST_DIR`
// form is reported so it cannot silently escape the guard.
function embeddedPaths(file, source, root) {
  const found = []
  const unsupported = []
  const start = /include_(?:str|bytes)!\s*\(/g
  for (const match of source.matchAll(start)) {
    const afterOpen = match.index + match[0].length
    plainInclude.lastIndex = afterOpen
    manifestInclude.lastIndex = afterOpen
    const plain = plainInclude.exec(source)
    if (plain) {
      found.push(path.resolve(path.dirname(file), literalValue(plain[1])))
      continue
    }
    const manifest = manifestInclude.exec(source)
    if (manifest) {
      const relative = literalValue(manifest[1]).replace(/^[\\/]+/, '')
      found.push(path.resolve(crateDirectory(file, root), relative))
      continue
    }
    if (source.slice(afterOpen, afterOpen + 400).includes('CARGO_MANIFEST_DIR')) {
      unsupported.push(`${path.relative(root, file)}: ${match[0]}...`)
    }
  }
  return { found, unsupported }
}

// Repo-relative paths of every file that Rust embeds, mapped to its users.
function includedFiles(root) {
  const included = new Map()
  const unsupported = []
  for (const file of rustFiles(path.join(root, 'crates'))) {
    const result = embeddedPaths(file, readFileSync(file, 'utf8'), root)
    unsupported.push(...result.unsupported)
    for (const absolute of result.found) {
      const resolved = path.relative(root, absolute).split(path.sep).join('/')
      const users = included.get(resolved) ?? []
      users.push(path.relative(root, file))
      included.set(resolved, users)
    }
  }
  return { included, unsupported }
}

// Documentation the `pull_request.paths` filter skips: anything under `docs/`
// and Markdown files at the repository root.
function isSkippedDocumentation(repoPath) {
  const parts = repoPath.split('/')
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
// needs no YAML dependency. Returns null when the workflow has no such list.
function pullRequestPaths(root, workflow) {
  const lines = readFileSync(
    path.join(root, '.github/workflows', workflow),
    'utf8',
  ).split(/\r?\n/)
  const significant = (line) => line.trim() !== '' && !line.trim().startsWith('#')

  const onIndex = lines.findIndex((line) => /^on\s*:\s*$/.test(line))
  if (onIndex === -1) return null

  let pullRequestIndex = -1
  for (let i = onIndex + 1; i < lines.length; i += 1) {
    if (!significant(lines[i])) continue
    if (indentOf(lines[i]) === 0) break
    if (/^\s+pull_request\s*:\s*$/.test(lines[i])) {
      pullRequestIndex = i
      break
    }
  }
  if (pullRequestIndex === -1) return null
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
  if (pathsIndex === -1) return null
  const pathsIndent = indentOf(lines[pathsIndex])

  const patterns = []
  for (let i = pathsIndex + 1; i < lines.length; i += 1) {
    if (!significant(lines[i])) continue
    const item = lines[i].match(/^(\s*)-\s+(.*?)\s*(?:#.*)?$/)
    if (!item || item[1].length < pathsIndent) break
    patterns.push(unquote(item[2]))
  }
  return patterns.length > 0 ? patterns : null
}

// Minimal GitHub filter-pattern matcher: `*` matches zero or more characters
// except `/`, `**` matches zero or more of any character, `?` matches one
// character except `/`; everything else is literal.
function globMatches(pattern, repoPath) {
  let expression = ''
  for (let i = 0; i < pattern.length; i += 1) {
    const character = pattern[i]
    if (character === '*' && pattern[i + 1] === '*') {
      expression += '.*'
      i += 1
    } else if (character === '*') {
      expression += '[^/]*'
    } else if (character === '?') {
      expression += '[^/]'
    } else {
      expression += character.replace(/[.+^${}()|[\]\\]/g, '\\$&')
    }
  }
  return new RegExp(`^${expression}$`).test(repoPath)
}

// GitHub evaluates path patterns in order and the last matching pattern wins:
// a positive match includes the path, a `!` match excludes it again.
function triggersWorkflow(patterns, repoPath) {
  let included = false
  for (const pattern of patterns) {
    const negated = pattern.startsWith('!')
    if (globMatches(negated ? pattern.slice(1) : pattern, repoPath)) {
      included = !negated
    }
  }
  return included
}

// Workflows whose `pull_request.paths` filter excludes documentation.
function documentationFilteredWorkflows(root) {
  const filtered = new Map()
  for (const entry of readdirSync(path.join(root, '.github/workflows'))) {
    if (!entry.endsWith('.yml')) continue
    const patterns = pullRequestPaths(root, entry)
    if (patterns?.some((pattern) => documentationExclusions.includes(pattern))) {
      filtered.set(entry, patterns)
    }
  }
  return filtered
}

// Every problem that would let a documentation change skip a filtered workflow
// even though Rust embeds that documentation.
function findViolations(root) {
  const { included, unsupported } = includedFiles(root)
  const violations = unsupported.map(
    (use) => `unsupported CARGO_MANIFEST_DIR include form in ${use}`,
  )
  for (const [workflow, patterns] of documentationFilteredWorkflows(root)) {
    for (const [repoPath, users] of included) {
      if (
        isSkippedDocumentation(repoPath) &&
        !triggersWorkflow(patterns, repoPath)
      ) {
        violations.push(
          `${workflow}: pull_request.paths must re-include "${repoPath}" after the exclusions (embedded by ${users.join(', ')}); otherwise a change to it skips this workflow`,
        )
      }
    }
  }
  return violations
}

test('documentation read by include_str!/include_bytes! re-triggers filtered workflows', () => {
  const filtered = documentationFilteredWorkflows(repoRoot)
  for (const workflow of knownFilteredWorkflows) {
    assert.ok(
      filtered.has(workflow),
      `${workflow}: expected a documentation-skipping pull_request.paths list; the parser is probably broken`,
    )
  }

  const { included } = includedFiles(repoRoot)
  assert.ok(
    [...included.keys()].some(isSkippedDocumentation),
    'expected at least one documentation file embedded by Rust code; the scan is probably broken',
  )

  assert.deepEqual(findViolations(repoRoot), [], 'should have no violations')
})

test('glob matcher follows GitHub filter pattern semantics', () => {
  assert.ok(globMatches('**', 'docs/a.md'), '** should match nested paths')
  assert.ok(
    !triggersWorkflow(
      ['**', '!docs/**'],
      'docs/guide/integration-guide.md',
    ),
    '!docs/** should exclude the guide',
  )
  assert.ok(
    !triggersWorkflow(['**', '!*.md'], 'README.md'),
    '!*.md should exclude a root Markdown file',
  )
  assert.ok(
    triggersWorkflow(['**', '!*.md'], 'crates/x/README.md'),
    '!*.md should not exclude nested Markdown files',
  )
  assert.ok(
    triggersWorkflow(
      ['**', '!docs/**', 'docs/guide/integration-guide.md'],
      'docs/guide/integration-guide.md',
    ),
    'a re-include after the exclusion should win',
  )
  assert.ok(
    !triggersWorkflow(
      ['**', 'docs/guide/integration-guide.md', '!docs/**'],
      'docs/guide/integration-guide.md',
    ),
    'a re-include before the exclusion should lose',
  )
})

// Builds a fake repository with one crate, one embedding source file and one
// workflow, runs the guard, and removes the fixture.
function violationsFor({ source, patterns }) {
  const root = mkdtempSync(path.join(os.tmpdir(), 'ci-doc-paths-'))
  try {
    mkdirSync(path.join(root, 'crates/fake/src'), { recursive: true })
    mkdirSync(path.join(root, '.github/workflows'), { recursive: true })
    writeFileSync(path.join(root, 'crates/fake/Cargo.toml'), '[package]\n')
    writeFileSync(path.join(root, 'crates/fake/src/lib.rs'), source)
    writeFileSync(
      path.join(root, '.github/workflows/fake.yml'),
      `name: fake\non:\n  pull_request:\n    paths:\n${patterns
        .map((pattern) => `      - "${pattern}"`)
        .join('\n')}\n`,
    )
    return findViolations(root)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
}

const guide = 'docs/guide/x.md'
const correctOrder = ['**', '!docs/**', '!*.md', guide]
const embeddingForms = {
  plain: `const A: &str = include_str!("../../../${guide}");`,
  raw: `const A: &str = include_str!(r#"../../../${guide}"#);`,
  manifest: `const A: &str = include_str!(concat!(\n    env!("CARGO_MANIFEST_DIR"),\n    "/../../${guide}"\n));`,
  manifestRaw: `const A: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), r"/../../${guide}"));`,
}

for (const [form, source] of Object.entries(embeddingForms)) {
  test(`guard accepts a correctly ordered re-include for ${form} embeds`, () => {
    assert.deepEqual(violationsFor({ source, patterns: correctOrder }), [])
  })

  test(`guard reports a missing re-include for ${form} embeds`, () => {
    const violations = violationsFor({
      source,
      patterns: ['**', '!docs/**', '!*.md'],
    })
    assert.equal(violations.length, 1, 'should report exactly one violation')
    assert.match(violations[0], new RegExp(`fake\\.yml.*${guide}`))
  })
}

test('guard reports a re-include placed before the exclusion', () => {
  const violations = violationsFor({
    source: embeddingForms.plain,
    patterns: ['**', guide, '!docs/**', '!*.md'],
  })
  assert.equal(violations.length, 1, 'should report exactly one violation')
})

test('guard ignores OUT_DIR includes but reports unparsable manifest forms', () => {
  assert.deepEqual(
    violationsFor({
      source: 'include_str!(concat!(env!("OUT_DIR"), "/x.rs"));',
      patterns: ['**', '!docs/**'],
    }),
    [],
  )
  const violations = violationsFor({
    source:
      'include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/", "x.md"));',
    patterns: ['**', '!docs/**'],
  })
  assert.equal(violations.length, 1, 'should report the unsupported form')
})
