/** Local admin endpoints (AC-28/29): persistent-log export and the debug ring.
 *
 *  They are plain HTTP rather than WS commands because they move files, not device traffic.
 *  The same one-time token and loopback restriction apply (R34).
 */
import { currentToken } from './ws'

export interface LogFileInfo {
  name: string
  sizeBytes: number
  modifiedAtMs: number
}

export interface DebugRecord {
  tsMs: number
  tsText: string
  level: string
  target: string
  message: string
}

async function call<T>(method: 'GET' | 'POST', path: string, body?: unknown): Promise<T> {
  const token = currentToken()
  const sep = path.includes('?') ? '&' : '?'
  const res = await fetch(`${path}${sep}token=${encodeURIComponent(token)}`, {
    method,
    headers: body === undefined ? undefined : { 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  const text = await res.text()
  let parsed: { ok?: boolean; data?: T; error?: { message?: string } } | null = null
  try {
    parsed = text ? JSON.parse(text) : null
  } catch {
    parsed = null
  }
  if (!res.ok || parsed?.ok === false) {
    throw new Error(parsed?.error?.message ?? `HTTP ${res.status}`)
  }
  return parsed?.data as T
}

export function listLogFiles() {
  return call<{ dir: string; files: LogFileInfo[] }>('GET', '/api/logs/files')
}

export function exportLogs() {
  return call<{ path: string; files: number; manifestEntries: number }>('POST', '/api/logs/export', {})
}

export function fetchDebugLog(limit = 200) {
  return call<{ total: number; capacity: number; records: DebugRecord[] }>(
    'GET',
    `/api/logs/debug?limit=${limit}`,
  )
}

export function saveDebugLog() {
  return call<{ path: string }>('POST', '/api/logs/debug/save', {})
}
