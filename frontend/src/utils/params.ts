import type { ParamMeta } from '../types/protocol'

/** Curve colours — one system, readable on both pale-cyan and deep-teal themes. */
export const PALETTE = ['#2aa7b8', '#7c6ee6', '#e08b3f', '#3aa57a', '#d45d8a', '#5b8def']

export function groupNames(params: ParamMeta[]): string[] {
  const seen: string[] = []
  for (const p of params) if (!seen.includes(p.group)) seen.push(p.group)
  return seen
}

/** Groups matching any pattern; table-driven, never hard-codes a parameter list. */
export function matchGroups(params: ParamMeta[], ...patterns: RegExp[]): string[] {
  const all = groupNames(params)
  return all.filter((g) => patterns.some((re) => re.test(g)))
}

export function itemsOf(params: ParamMeta[], group: string): ParamMeta[] {
  return params.filter((p) => p.group === group)
}

export function fmtValue(v: number | null | undefined, param?: ParamMeta): string {
  if (v == null || !Number.isFinite(v)) return '—'
  const step = param?.step ?? 0
  if (step > 0 && step < 1) {
    const digits = Math.min(6, Math.max(0, Math.ceil(-Math.log10(step))))
    return v.toFixed(digits)
  }
  return Number.isInteger(v) ? String(v) : v.toFixed(2)
}

export function fmtTime(ms: number): string {
  const d = new Date(ms)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}.${String(d.getMilliseconds()).padStart(3, '0')}`
}

export function fmtUid(uid: string): string {
  if (!uid) return '—'
  return uid
}
