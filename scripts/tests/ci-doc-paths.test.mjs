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
// filter excludes some paths, so a broken parser cannot empty the checked list.
const knownFilteredWorkflows = [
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

// A plain or raw (`r"..."`, `r#"..."#`, any number of `#`) string literal.
const literal = String.raw`(?:r(#*)"[\s\S]*?"\1|"(?:[^"\\]|\\.)*")`
const patterns = {
  start: /\binclude(?:_str|_bytes)?!/g,
  space: /\s*/y,
  literal: new RegExp(literal, 'y'),
}

// Rust macros accept any of these delimiter pairs around their arguments.
const closingDelimiter = { '(': ')', '[': ']', '{': '}' }

// Consumes `pattern` at `position`; returns the match or null.
function eat(source, pattern, position) {
  pattern.lastIndex = position
  return pattern.exec(source)
}

// Skips whitespace and comments, which Rust treats alike: `//` to the end of
// the line and `/* ... */`, which nests. An unterminated block comment runs to
// the end of the source, so the caller's next match fails.
function skipTrivia(source, position) {
  for (;;) {
    position += eat(source, patterns.space, position)[0].length
    if (source.startsWith('//', position)) {
      const end = source.indexOf('\n', position)
      position = end === -1 ? source.length : end
    } else if (source.startsWith('/*', position)) {
      let depth = 0
      do {
        if (source.startsWith('/*', position)) {
          depth += 1
          position += 2
        } else if (source.startsWith('*/', position)) {
          depth -= 1
          position += 2
        } else {
          position += 1
        }
      } while (depth > 0 && position < source.length)
    } else {
      return position
    }
  }
}

// After a macro's `!`: skips trivia and consumes the opening delimiter.
// Returns the expected closing delimiter and the position after the opener,
// or null.
function macroOpen(source, afterBang) {
  const position = skipTrivia(source, afterBang)
  const close = closingDelimiter[source[position]]
  return close ? { close, position: position + 1 } : null
}

// Consumes the `name!(` of a named macro call at `position`, or returns null.
function namedMacroOpen(source, position, name) {
  if (!source.startsWith(`${name}!`, position)) return null
  return macroOpen(source, position + name.length + 1)
}

// Consumes an optional trailing comma and the closing delimiter; returns the
// position after it, or null.
function closeArguments(source, position, close) {
  position = skipTrivia(source, position)
  if (source[position] === ',') position = skipTrivia(source, position + 1)
  return source[position] === close ? position + 1 : null
}

// Consumes `env!("CARGO_MANIFEST_DIR")`; returns the position after it, or
// null.
function manifestDir(source, position) {
  const open = namedMacroOpen(source, position, 'env')
  if (!open) return null
  position = skipTrivia(source, open.position)
  const key = eat(source, patterns.literal, position)
  if (!key || literalValue(key[0]) !== 'CARGO_MANIFEST_DIR') return null
  return closeArguments(source, position + key[0].length, open.close)
}

// Parses the argument of one include macro, given its opener: a literal, or
// `concat!(...)` of string literals optionally led by
// `env!("CARGO_MANIFEST_DIR")`. Comments may appear wherever whitespace may.
// Returns null for any other form.
function parseIncludeArgument(source, open) {
  let position = skipTrivia(source, open.position)
  const parts = []
  let manifest = false
  const concat = namedMacroOpen(source, position, 'concat')
  if (concat) {
    position = skipTrivia(source, concat.position)
    for (;;) {
      const afterManifest = manifestDir(source, position)
      const literalMatch = eat(source, patterns.literal, position)
      if (afterManifest !== null && parts.length === 0 && !manifest) {
        manifest = true
        position = afterManifest
      } else if (literalMatch) {
        parts.push(literalValue(literalMatch[0]))
        position += literalMatch[0].length
      } else {
        return null
      }
      position = skipTrivia(source, position)
      const comma = source[position] === ','
      if (comma) position = skipTrivia(source, position + 1)
      if (source[position] === concat.close) {
        position += 1
        break
      }
      if (!comma) return null
    }
    if (parts.length === 0) return null
  } else {
    const literalMatch = eat(source, patterns.literal, position)
    if (!literalMatch) return null
    parts.push(literalValue(literalMatch[0]))
    position += literalMatch[0].length
  }
  if (closeArguments(source, position, open.close) === null) return null
  return { value: parts.join(''), manifest }
}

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

// Embedded paths found in one Rust source file, as absolute paths. Handles
// `include_str!`, `include_bytes!` and `include!` with a literal, or with
// `concat!` of literals optionally led by `env!("CARGO_MANIFEST_DIR")`. Other
// forms (for example `env!("OUT_DIR")`) are ignored; an unparsable form that
// mentions `CARGO_MANIFEST_DIR` is reported so it cannot silently escape the
// guard. Files read at runtime (for example `fs::read`) are out of scope: the
// guard only covers compile-time embedding.
function embeddedPaths(file, source, root) {
  const found = []
  const unsupported = []
  for (const match of source.matchAll(patterns.start)) {
    const afterOpen = match.index + match[0].length
    const open = macroOpen(source, afterOpen)
    const parsed = open && parseIncludeArgument(source, open)
    if (parsed) {
      const base = parsed.manifest
        ? crateDirectory(file, root)
        : path.dirname(file)
      const relative = parsed.manifest
        ? parsed.value.replace(/^[\\/]+/, '')
        : parsed.value
      found.push(path.resolve(base, relative))
    } else if (
      source.slice(afterOpen, afterOpen + 400).includes('CARGO_MANIFEST_DIR')
    ) {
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

function indentOf(line) {
  return line.length - line.trimStart().length
}

function unquote(value) {
  return value.replace(/^(["'])(.*)\1$/, '$2')
}

const pullRequestTriggers = ['pull_request', 'pull_request_target']

function significant(line) {
  return line.trim() !== '' && !line.trim().startsWith('#')
}

// Lines of the block under `key:` (children are indented deeper than the
// key), or null when the key is absent or has an inline value.
function childBlock(lines, from, until, key) {
  const keyLine = new RegExp(`^\\s*${key}\\s*:\\s*(?:#.*)?$`)
  for (let i = from; i < until; i += 1) {
    if (!significant(lines[i])) continue
    if (!keyLine.test(lines[i])) continue
    const indent = indentOf(lines[i])
    let end = i + 1
    while (
      end < until &&
      (!significant(lines[end]) || indentOf(lines[end]) > indent)
    ) {
      end += 1
    }
    return { start: i, end, indent }
  }
  return null
}

// Workflow forms the line-based parser cannot evaluate; each one would let a
// filter go unchecked, so they are reported instead of skipped.
function workflowFormProblems(workflow, lines) {
  const problems = []
  const fail = (reason) =>
    problems.push(`${workflow}: ${reason}; the documentation-path guard cannot evaluate it`)
  if (lines.some((line) => /^["']on["']\s*:/.test(line))) {
    fail('top-level `on` key is quoted')
  }
  const inlineOn = lines.find((line) => /^on\s*:\s*[^\s#]/.test(line))
  if (inlineOn && /paths/.test(inlineOn)) {
    fail('`on:` uses an inline value with `paths`')
  }
  const onIndex = lines.findIndex((line) => /^on\s*:\s*(?:#.*)?$/.test(line))
  if (onIndex === -1) return problems
  let onEnd = onIndex + 1
  while (
    onEnd < lines.length &&
    (!significant(lines[onEnd]) || indentOf(lines[onEnd]) > 0)
  ) {
    onEnd += 1
  }
  for (let i = onIndex + 1; i < onEnd; i += 1) {
    const inline = lines[i].match(
      /^\s+(pull_request(?:_target)?)\s*:\s*([^\s#].*)$/,
    )
    if (inline && /paths/.test(inline[2])) {
      fail(`\`${inline[1]}\` uses an inline value with \`paths\``)
    }
  }
  for (const trigger of pullRequestTriggers) {
    const block = childBlock(lines, onIndex + 1, onEnd, trigger)
    if (!block) continue
    for (let i = block.start + 1; i < block.end; i += 1) {
      if (/^\s+paths-ignore\s*:/.test(lines[i])) {
        fail(`\`${trigger}\` uses \`paths-ignore\``)
      }
      if (/^\s+paths\s*:\s*[^\s#]/.test(lines[i])) {
        fail(`\`${trigger}.paths\` is a flow-style list`)
      }
    }
  }
  return problems
}

// Reads `on.<trigger>.paths` (block style) with a line-based scan so the test
// needs no YAML dependency. Returns null when the workflow has no such list.
function pullRequestPaths(lines, trigger) {
  const on = childBlock(lines, 0, lines.length, 'on')
  if (!on || on.indent !== 0) return null
  const block = childBlock(lines, on.start + 1, on.end, trigger)
  if (!block) return null
  const paths = childBlock(lines, block.start + 1, block.end, 'paths')
  if (!paths) return null
  const found = []
  for (let i = paths.start + 1; i < paths.end; i += 1) {
    if (!significant(lines[i])) continue
    const item = lines[i].match(/^\s*-\s+(.*?)\s*(?:#.*)?$/)
    if (item) found.push(unquote(item[1]))
  }
  return found.length > 0 ? found : null
}

// Minimal GitHub filter-pattern matcher: `*` matches zero or more characters
// except `/`, `**` matches zero or more of any character, `**/` matches zero
// or more directories and a trailing `/**` also matches the directory itself.
// GitHub gives `?`, `+` and `[]` other meanings; patterns using them are
// reported as unevaluable by `filteredWorkflows` instead of matched here.
function globMatches(pattern, repoPath) {
  let expression = ''
  for (let i = 0; i < pattern.length; i += 1) {
    const character = pattern[i]
    if (character === '*' && pattern[i + 1] === '*') {
      const atStart = i === 0
      const afterSlash = pattern[i - 1] === '/'
      const beforeSlash = pattern[i + 2] === '/'
      const atEnd = i + 2 === pattern.length
      if (beforeSlash && (atStart || afterSlash)) {
        // `**/` at the start or after a `/`: zero or more directories.
        expression += '(?:.*/)?'
        i += 2
      } else if (atEnd && afterSlash) {
        // Trailing `/**`: the directory itself or anything inside it.
        expression = expression.slice(0, -1) + '(?:/.*)?'
        i += 1
      } else {
        expression += '.*'
        i += 1
      }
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

// Workflows whose `pull_request` or `pull_request_target` paths filter has any
// `!` pattern, plus the
// workflow forms the parser cannot evaluate.
function filteredWorkflows(root) {
  const filtered = new Map()
  const problems = []
  const directory = path.join(root, '.github/workflows')
  for (const entry of readdirSync(directory)) {
    if (entry.endsWith('.yaml')) {
      problems.push(
        `${entry}: workflows must use the .yml extension; the documentation-path guard only parses .yml files`,
      )
    }
    if (!entry.endsWith('.yml')) continue
    const lines = readFileSync(path.join(directory, entry), 'utf8').split(
      /\r?\n/,
    )
    problems.push(...workflowFormProblems(entry, lines))
    for (const trigger of pullRequestTriggers) {
      const found = pullRequestPaths(lines, trigger)
      if (!found?.some((pattern) => pattern.startsWith('!'))) continue
      for (const pattern of found) {
        if (/[?+[\]]/.test(pattern)) {
          problems.push(
            `${entry}: \`${trigger}.paths\` pattern "${pattern}" uses ?, + or []; the documentation-path guard cannot evaluate it`,
          )
        }
      }
      filtered.set(trigger === 'pull_request' ? entry : `${entry} (${trigger})`, found)
    }
  }
  return { filtered, problems }
}

// Every problem that would let a change to an embedded file skip a filtered
// workflow even though Rust embeds that file.
function findViolations(root) {
  const { included, unsupported } = includedFiles(root)
  const { filtered, problems } = filteredWorkflows(root)
  const violations = [
    ...unsupported.map(
      (use) => `unsupported CARGO_MANIFEST_DIR include form in ${use}`,
    ),
    ...problems,
  ]
  for (const [workflow, workflowPatterns] of filtered) {
    for (const [repoPath, users] of included) {
      if (!triggersWorkflow(workflowPatterns, repoPath)) {
        violations.push(
          `${workflow}: pull_request.paths must re-include "${repoPath}" after the exclusions (embedded by ${users.join(', ')}); otherwise a change to it skips this workflow`,
        )
      }
    }
  }
  return violations
}

test('documentation read by include_str!/include_bytes! re-triggers filtered workflows', () => {
  const { filtered } = filteredWorkflows(repoRoot)
  for (const workflow of knownFilteredWorkflows) {
    assert.ok(
      filtered.has(workflow),
      `${workflow}: expected a pull_request.paths list with exclusions; the parser is probably broken`,
    )
  }

  const { included } = includedFiles(repoRoot)
  assert.ok(
    [...included.keys()].some((repoPath) => repoPath.startsWith('docs/')),
    'expected at least one file under docs/ embedded by Rust code; the scan is probably broken',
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
  assert.ok(globMatches('docs/**', 'docs'), 'docs/** should match docs')
  assert.ok(globMatches('docs/**', 'docs/x'), 'docs/** should match docs/x')
  assert.ok(
    globMatches('docs/**/*.md', 'docs/hello.md'),
    'docs/**/*.md should match a direct child',
  )
  assert.ok(
    globMatches('docs/**/*.md', 'docs/a/b.md'),
    'docs/**/*.md should match a nested file',
  )
  assert.ok(
    globMatches('**/*.md', 'README.md'),
    '**/*.md should match a root file',
  )
  assert.ok(
    globMatches('**/*.md', 'crates/x/README.md'),
    '**/*.md should match a nested file',
  )
  assert.ok(
    !globMatches('docs/**/*.md', 'docs/a.txt'),
    'docs/**/*.md should not match other extensions',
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
// workflow, runs the guard, and removes the fixture. `workflow` replaces the
// generated workflow text and `workflowName` its file name.
function violationsFor({
  source,
  patterns,
  workflow,
  workflowName = 'fake.yml',
  extraFiles = [],
}) {
  const root = mkdtempSync(path.join(os.tmpdir(), 'ci-doc-paths-'))
  try {
    mkdirSync(path.join(root, 'crates/fake/src'), { recursive: true })
    mkdirSync(path.join(root, '.github/workflows'), { recursive: true })
    writeFileSync(path.join(root, 'crates/fake/Cargo.toml'), '[package]\n')
    writeFileSync(path.join(root, 'crates/fake/src/lib.rs'), source)
    for (const file of extraFiles) {
      mkdirSync(path.dirname(path.join(root, file)), { recursive: true })
      writeFileSync(path.join(root, file), '')
    }
    writeFileSync(
      path.join(root, '.github/workflows', workflowName),
      workflow ??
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
  // Rust treats comments as whitespace, so they must not hide an include.
  blockComment: `const A: &str = include_str!(/* Source example */ "../../../${guide}");`,
  lineComment: `const A: &str = include_str!(\n    // Source example\n    "../../../${guide}",\n);`,
  nestedComment: `const A: &str = include_str! /* a /* b */ c */ ("../../../${guide}");`,
  manifestComments: `const A: &str = include_str!(concat!(\n    // Crate root.\n    env!(/* key */ "CARGO_MANIFEST_DIR"),\n    /* path */ "/../../${guide}", // trailing\n));`,
  // Macro arguments may use brackets or braces as well as parentheses.
  brackets: `const A: &str = include_str!["../../../${guide}"];`,
  braces: `const A: &str = include_str!{concat![env!{"CARGO_MANIFEST_DIR"}, "/../../${guide}"]};`,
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
      'include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/", name!()));',
    patterns: ['**', '!docs/**'],
  })
  assert.equal(violations.length, 1, 'should report the unsupported form')
  assert.match(violations[0], /unsupported CARGO_MANIFEST_DIR/)
})

const multiLiteral = {
  source: 'const A: &str = include_str!(concat!("../../../docs/", "guide/x.md"));',
}

test('guard resolves multi-literal concat without CARGO_MANIFEST_DIR', () => {
  const missing = violationsFor({
    ...multiLiteral,
    patterns: ['**', '!docs/**', '!*.md'],
  })
  assert.equal(missing.length, 1, 'should report the missing re-include')
  assert.match(missing[0], new RegExp(guide))
  assert.deepEqual(
    violationsFor({ ...multiLiteral, patterns: correctOrder }),
    [],
  )
})

test('guard resolves multi-literal concat with CARGO_MANIFEST_DIR', () => {
  const source =
    'const A: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/", "guide/x.md"));'
  assert.equal(
    violationsFor({ source, patterns: ['**', '!docs/**'] }).length,
    1,
    'should report the missing re-include',
  )
  assert.deepEqual(violationsFor({ source, patterns: correctOrder }), [])
})

test('guard scans include! as well as include_str!', () => {
  const source = `include!("../../../${guide}");`
  assert.equal(
    violationsFor({ source, patterns: ['**', '!docs/**'] }).length,
    1,
    'should report the missing re-include',
  )
  assert.deepEqual(violationsFor({ source, patterns: correctOrder }), [])
})

test('guard reports a filtered embed under a nested Markdown exclusion', () => {
  const source = 'include_str!("../README.md");'
  const readme = 'crates/fake/README.md'
  const violations = violationsFor({
    source,
    patterns: ['**', '!**/*.md'],
  })
  assert.equal(violations.length, 1, 'should report the nested README')
  assert.match(violations[0], new RegExp(readme))
  assert.deepEqual(
    violationsFor({ source, patterns: ['**', '!**/*.md', readme] }),
    [],
  )
})

test('guard reports forms of workflow it cannot evaluate', () => {
  const source = embeddingForms.plain
  const withPaths = (body) => `name: fake\non:\n${body}\n`
  const cases = {
    'paths-ignore': withPaths(
      '  pull_request:\n    paths-ignore:\n      - "docs/**"',
    ),
    'paths-ignore on pull_request_target': withPaths(
      '  pull_request_target:\n    paths-ignore:\n      - "docs/**"',
    ),
    'flow-style paths': withPaths(
      '  pull_request:\n    paths: ["**", "!docs/**"]',
    ),
    'quoted on key': `name: fake\n"on":\n  pull_request:\n    paths:\n      - "**"\n`,
  }
  for (const [name, workflow] of Object.entries(cases)) {
    const violations = violationsFor({ source, workflow })
    assert.equal(violations.length, 1, `${name}: should report one violation`)
    assert.match(violations[0], /cannot evaluate/, name)
  }
  const yaml = violationsFor({
    source,
    workflow: 'name: fake\non:\n  push:\n',
    workflowName: 'fake.yaml',
  })
  assert.equal(yaml.length, 1, 'should report the .yaml workflow')
  assert.match(yaml[0], /\.yml extension/)
})

test('guard evaluates trigger and paths keys that carry trailing comments', () => {
  const violations = violationsFor({
    source: embeddingForms.plain,
    workflow: `name: fake\non:\n  pull_request: # e2e\n    paths: # skip docs\n      - "**"\n      - "!docs/**"\n`,
  })
  assert.equal(violations.length, 1, 'should report the missing re-include')
  assert.match(violations[0], /fake\.yml.*docs\/guide\/x\.md/)
})

test('guard evaluates block-style pull_request_target paths', () => {
  const violations = violationsFor({
    source: embeddingForms.plain,
    workflow: `name: fake\non:\n  pull_request_target:\n    paths:\n      - "**"\n      - "!docs/**"\n`,
  })
  assert.equal(violations.length, 1, 'should report the missing re-include')
  assert.match(violations[0], /fake\.yml \(pull_request_target\)/)
})

test('guard reports filter patterns using ?, + or []', () => {
  const violations = violationsFor({
    source: embeddingForms.plain,
    patterns: ['**', '!docs/**', 'docs/guide/x.m?'],
  })
  assert.ok(
    violations.some((violation) => /uses \?, \+ or \[\]/.test(violation)),
    'should report the unevaluable pattern',
  )
})
