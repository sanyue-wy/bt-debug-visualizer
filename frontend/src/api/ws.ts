/** WebSocket client to bt-debugd (R8/R34).
 *
 *  - authentication uses the HttpOnly `btdv_token` cookie set by the initial page load; the
 *    one-time token is never repeated in request URLs (it only bootstraps the first navigation)
 *  - every request carries a `rid`, echoed by the backend, so concurrent commands never mix up
 *  - reconnects with exponential backoff (1 s → 10 s) and rejects pending requests on close
 */
import type { ResultMsg, ServerEvent } from '../types/protocol'

type Pending = {
  resolve: (value: ResultMsg) => void
  timer: ReturnType<typeof setTimeout>
}

const pending = new Map<number, Pending>()
const eventHandlers = new Set<(ev: ServerEvent | { type: 'ws_open' } | { type: 'ws_close' }) => void>()
let socket: WebSocket | null = null
let nextRid = 1
let reconnectTimer: ReturnType<typeof setTimeout> | null = null
let backoff = 1000
let manualClose = false

export function onEvent(cb: (ev: ServerEvent | { type: 'ws_open' } | { type: 'ws_close' }) => void) {
  eventHandlers.add(cb)
  return () => eventHandlers.delete(cb)
}

export function isOpen() {
  return socket?.readyState === WebSocket.OPEN
}

function emit(ev: ServerEvent | { type: 'ws_open' } | { type: 'ws_close' }) {
  for (const cb of eventHandlers) cb(ev)
}

export function connect() {
  manualClose = false
  open()
}

function open() {
  const scheme = location.protocol === 'https:' ? 'wss' : 'ws'
  socket = new WebSocket(`${scheme}://${location.host}/ws`)
  socket.onopen = () => {
    backoff = 1000
    emit({ type: 'ws_open' })
  }
  socket.onmessage = (ev) => {
    let msg: ServerEvent | ResultMsg
    try {
      msg = JSON.parse(ev.data)
    } catch {
      return
    }
    if (msg.type === 'result') {
      if (msg.rid == null) return
      const p = pending.get(msg.rid)
      if (!p) return
      pending.delete(msg.rid)
      clearTimeout(p.timer)
      p.resolve(msg)
      return
    }
    emit(msg as ServerEvent)
  }
  socket.onclose = () => {
    emit({ type: 'ws_close' })
    for (const [rid, p] of pending) {
      clearTimeout(p.timer)
      p.resolve({ type: 'result', request: '', ok: false, error: { code: 5009, message: '后端连接已断开' } })
      pending.delete(rid)
    }
    socket = null
    if (!manualClose) {
      reconnectTimer = setTimeout(open, backoff)
      backoff = Math.min(backoff * 2, 10_000)
    }
  }
  socket.onerror = () => {
    /* onclose follows and handles the retry */
  }
}

export function close() {
  manualClose = true
  if (reconnectTimer) clearTimeout(reconnectTimer)
  socket?.close()
  socket = null
}

/** Send one command and resolve with the backend `result` frame. */
export function request<T = unknown>(
  type: string,
  extra: Record<string, unknown> = {},
  timeoutMs = 30_000,
): Promise<{ ok: true; data: T } | { ok: false; error: { code: number; message: string; meaning?: string; action?: string } }> {
  if (!socket || socket.readyState !== WebSocket.OPEN) {
    return Promise.resolve({ ok: false, error: { code: 5009, message: '后端未连接' } })
  }
  const rid = nextRid++
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      pending.delete(rid)
      resolve({ ok: false, error: { code: 0, message: `请求超时（${timeoutMs / 1000} s）` } })
    }, timeoutMs)
    pending.set(rid, {
      resolve: (msg) => resolve(msg.ok ? { ok: true, data: msg.data as T } : { ok: false, error: msg.error }),
      timer,
    })
    socket!.send(JSON.stringify({ type, rid, ...extra }))
  })
}
