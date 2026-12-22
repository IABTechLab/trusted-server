#!/usr/bin/env node
// Points the smoke workspace's copy of edgezero.toml at the smoke's Axum
// binary, for smoke-axum.sh. Adapter paths stay project-relative, as EdgeZero
// `config push` requires; smoke-axum.sh mirrors the manifests they name.
//
// Only one-line string assignments are rewritten. Every other byte of the
// manifest is kept, and anything this bounded editor cannot identify exactly
// once fails rather than being guessed at.

import { readFileSync, writeFileSync } from 'node:fs'

/** A manifest the bounded editor cannot rewrite safely. */
export class ManifestError extends Error {}

const HEADER = /^\s*\[([A-Za-z0-9_.-]+)\]\s*(?:#.*)?$/
const ASSIGNMENT = /^(\s*)([A-Za-z0-9_-]+)\s*=\s*(.*)$/
const SERVE = 'adapters.axum.commands.serve'

/** Parses a one-line TOML basic or literal string, with an optional comment. */
function parseString(value, where) {
  const literal = value.match(/^'([^']*)'\s*(?:#.*)?$/)
  if (literal) return literal[1]
  const basic = value.match(/^"((?:[^"\\]|\\.)*)"\s*(?:#.*)?$/)
  if (!basic) {
    throw new ManifestError(`Expected an Axum serve command and string fixture paths: ${where}`)
  }
  const simple = { b: '\b', t: '\t', n: '\n', f: '\f', r: '\r', '"': '"', '\\': '\\' }
  return basic[1].replace(/\\(u[0-9A-Fa-f]{4}|U[0-9A-Fa-f]{8}|.)/g, (_, escape) => {
    if (escape.length > 1) return String.fromCodePoint(Number.parseInt(escape.slice(1), 16))
    if (!(escape in simple)) throw new ManifestError(`Invalid escape in ${where}`)
    return simple[escape]
  })
}

/** Every bare-key assignment, by dotted table path, with its line. */
function assignments(lines) {
  const found = new Map()
  const tables = new Set()
  let table = ''
  for (const [index, line] of lines.entries()) {
    const text = line.replace(/\r?\n$/, '')
    const header = text.match(HEADER)
    if (header) {
      table = header[1]
      tables.add(table)
      continue
    }
    const assignment = text.match(ASSIGNMENT)
    if (!assignment) continue
    const key = table ? `${table}.${assignment[2]}` : assignment[2]
    found.set(key, [
      ...(found.get(key) ?? []),
      { index, indent: assignment[1], name: assignment[2], raw: assignment[3] },
    ])
  }
  return { found, tables }
}

/** The one string assignment at `key`, or a failure naming it. */
function single(found, key) {
  const entries = found.get(key) ?? []
  if (entries.length > 1) {
    throw new ManifestError(`Ambiguous Axum serve command or fixture path: ${key}`)
  }
  if (entries.length === 0) {
    throw new ManifestError(`Expected an Axum serve command and string fixture paths: ${key}`)
  }
  return { entry: entries[0], value: parseString(entries[0].raw, key) }
}

/** One-line string values by dotted path, for checks that read the manifest back. */
export function stringValues(source) {
  const { found } = assignments(source.split(/(?<=\n)/))
  const values = new Map()
  for (const [key, entries] of found) {
    if (entries.length !== 1) continue
    try {
      values.set(key, parseString(entries[0].raw, key))
    } catch {
      // Only string values are reported.
    }
  }
  return values
}

/** Rewrites the Axum serve command to launch the smoke's binary. */
export function rewriteAxumManifest(source) {
  const lines = source.split(/(?<=\n)/)
  const { found } = assignments(lines)
  const { entry } = single(found, SERVE)
  lines[entry.index] = `${entry.indent}${entry.name} = ${JSON.stringify('exec "$AXUM_SMOKE_BINARY"')}\n`
  return lines.join('')
}

if (import.meta.main) {
  try {
    const [source, destination] = process.argv.slice(2)
    writeFileSync(destination, rewriteAxumManifest(readFileSync(source, 'utf8')))
  } catch (error) {
    process.stderr.write(`smoke-axum-manifest: ${error.message}\n`)
    process.exitCode = 1
  }
}
