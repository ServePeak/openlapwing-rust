// Parsing/formatting for per-provider custom HTTP headers and request-body
// fields. Errors are localized by the caller's translate function.

import type { TFunction } from 'i18next'

export type Translate = TFunction

export const FORBIDDEN_HEADER_NAMES = new Set([
  'host',
  'content-length',
  'transfer-encoding',
  'connection',
])

const HEADER_NAME_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/
// Reject CR/LF and control characters (header injection); tab is allowed.
const INVALID_HEADER_VALUE_RE = /[\r\n\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/

const canonicalHeaderName = (name: string): string =>
  name
    .toLowerCase()
    .split('-')
    .map((part) => (part ? part[0].toUpperCase() + part.slice(1) : part))
    .join('-')

export interface ParsedHeaders {
  value: Record<string, string>
  errors: string[]
}

/** Parses `Header-Name: value` lines; blank and #-comment lines are ignored. */
export function parseHeaderLines(text: string, t: Translate): ParsedHeaders {
  const value: Record<string, string> = {}
  const errors: string[] = []
  text.split('\n').forEach((rawLine, index) => {
    const line = rawLine.replace(/\r$/, '').trim()
    if (!line || line.startsWith('#')) return
    const lineNo = index + 1
    const idx = line.indexOf(':')
    if (idx <= 0) {
      errors.push(t('providers.custom_err_header_line', { line: lineNo }))
      return
    }
    const name = line.slice(0, idx).trim()
    const headerValue = line.slice(idx + 1).trim()
    if (!HEADER_NAME_RE.test(name)) {
      errors.push(t('providers.custom_err_header_name', { line: lineNo, name }))
      return
    }
    if (FORBIDDEN_HEADER_NAMES.has(name.toLowerCase())) {
      errors.push(t('providers.custom_err_header_forbidden', { line: lineNo, name }))
      return
    }
    if (INVALID_HEADER_VALUE_RE.test(headerValue)) {
      errors.push(t('providers.custom_err_header_value', { line: lineNo, name }))
      return
    }
    value[canonicalHeaderName(name)] = headerValue
  })
  return { value, errors }
}

export interface ParsedBody {
  value: Record<string, unknown>
  errors: string[]
}

/**
 * Parses either one JSON object for the whole textarea or one
 * `key: <JSON value>` entry per line.
 */
export function parseBodyLines(text: string, t: Translate): ParsedBody {
  const trimmed = text.trim()
  if (!trimmed) return { value: {}, errors: [] }
  if (trimmed.startsWith('{')) {
    try {
      const parsed = JSON.parse(trimmed)
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        return { value: {}, errors: [t('providers.custom_err_body_object')] }
      }
      return { value: parsed as Record<string, unknown>, errors: [] }
    } catch {
      return { value: {}, errors: [t('providers.custom_err_body_object')] }
    }
  }
  const value: Record<string, unknown> = {}
  const errors: string[] = []
  text.split('\n').forEach((rawLine, index) => {
    const line = rawLine.replace(/\r$/, '').trim()
    if (!line || line.startsWith('#')) return
    const lineNo = index + 1
    const idx = line.indexOf(':')
    if (idx <= 0) {
      errors.push(t('providers.custom_err_body_line', { line: lineNo }))
      return
    }
    const key = line.slice(0, idx).trim()
    const rawValue = line.slice(idx + 1).trim()
    if (!key) {
      errors.push(t('providers.custom_err_body_key', { line: lineNo }))
      return
    }
    try {
      value[key] = JSON.parse(rawValue)
    } catch {
      errors.push(t('providers.custom_err_body_value', { line: lineNo, key }))
    }
  })
  return { value, errors }
}

export function formatCustomHeaders(headers?: Record<string, string>): string {
  if (!headers) return ''
  return Object.entries(headers)
    .map(([name, value]) => `${name}: ${value}`)
    .join('\n')
}

export function formatCustomBody(body?: Record<string, unknown>): string {
  if (!body) return ''
  return Object.entries(body)
    .map(([key, value]) => `${key}: ${JSON.stringify(value)}`)
    .join('\n')
}
