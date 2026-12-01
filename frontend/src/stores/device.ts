import { computed, reactive, ref } from 'vue'
import { defineStore } from 'pinia'
import { close, connect, isOpen, onEvent, request } from '../api/ws'
import type {
  BatchOutcome,
  BleDeviceInfo,
  DevicePreset,
  DiffReport,
  ModelTable,
  ParamMeta,
  ParamSetInfo,
  Performance,
  PortInfo,
  ReadOutcome,
  ReasonEntry,
  ServerEvent,
  ServoOutcome,
  Status,
  TelemetryChannelMeta,
  WriteOutcome,
} from '../types/protocol'

export interface LogEvent {
  t: number
  type: string
  text: string
  code?: number | null
  action?: string
  hex?: string
}

export interface Toast {
  id: number
  kind: 'ok' | 'err' | 'info'
  text: string
  detail?: string
}

export interface ChannelSeries {
  t: number[]
  v: number[]
  illegal: boolean[]
}

const MAX_POINTS = 2400
/** Ring trim granularity: keeps the buffer between MAX_POINTS and MAX_POINTS + TRIM_CHUNK. */
const TRIM_CHUNK = 600
const MAX_EVENTS = 600

export const useDevice = defineStore('device', () => {
  const wsOpen = ref(false)
  const status = ref<Status | null>(null)
  const table = ref<ModelTable | null>(null)
  const perf = ref<Performance | null>(null)
  const events = ref<LogEvent[]>([])
  /** Raw wire frames live in their own ring so 20–100 Hz telemetry cannot evict transactions. */
  const frames = ref<LogEvent[]>([])
  const toasts = ref<Toast[]>([])
  const series = reactive<Record<string, ChannelSeries>>({})
  const channels = ref<string[]>([])
  const busy = ref<string | null>(null)
  const lastBatch = ref<BatchOutcome | null>(null)
  const lastServo = ref<ServoOutcome | null>(null)
  const diff = ref<DiffReport | null>(null)
  const calib = ref<{ phase: 'idle' | 'running' | 'done' | 'timeout'; result?: number; mask?: number }>({
    phase: 'idle',
  })
  /** Sealed display tables pushed in the WS `hello` event (reason codes, telemetry channels). */
  const reasons = ref<ReasonEntry[]>([])
  const telemetryMeta = ref<TelemetryChannelMeta[]>([])
  const stateReason = ref<{ code: number; label: string } | null>(null)
  const ports = ref<PortInfo[]>([])
  const bleDevices = ref<BleDeviceInfo[]>([])
  const bleScanning = ref(false)
  /** R24: default is no down-sampling; LTTB is an opt-in to keep the redraw rate up. */
  const downsample = ref(localStorage.getItem('btdv-downsample') === '1')
  function setDownsample(on: boolean) {
    downsample.value = on
    localStorage.setItem('btdv-downsample', on ? '1' : '0')
  }
  /** R15 performance panel: last write round-trip and the telemetry batch timestamps. */
  const lastWrite = ref<{ id: string; ms: number; ok: boolean; at: number } | null>(null)
  const telemetryTicks = ref<number[]>([])
  const telemetryHz = computed(() => {
    const now = Date.now()
    const recent = telemetryTicks.value.filter((t) => now - t < 5000)
    return recent.length ? Math.round((recent.length / 5) * 10) / 10 : 0
  })

  const confirmState = ref<{
    title: string
    lines: { label: string; value: string }[]
    okText: string
    danger: boolean
  } | null>(null)
  let confirmResolve: ((ok: boolean) => void) | null = null

  const theme = ref(localStorage.getItem('btdv-theme') ?? 'light')
  const accent = ref(localStorage.getItem('btdv-accent') ?? 'cyan')

  const connected = computed(() => status.value?.link ?? false)
  const state = computed(() => status.value?.state ?? 'disconnected')
  const stateLabel = computed(() => status.value?.stateLabel ?? '未连接')
  const pset = computed<ParamSetInfo | null>(() => status.value?.pset ?? null)
  const params = computed<ParamMeta[]>(() => table.value?.params ?? [])
  const groups = computed<string[]>(() => status.value?.groups ?? [])
  const values = computed<Record<string, number>>(() => status.value?.values ?? {})
  const illegal = computed(() => new Set(status.value?.illegal ?? []))
  const uid = computed(() => status.value?.hello?.uid ?? '')
  const reportHz = computed(() => status.value?.reportHz ?? 0)

  function applyTheme() {
    document.documentElement.dataset.theme = theme.value
    document.documentElement.dataset.accent = accent.value
    localStorage.setItem('btdv-theme', theme.value)
    localStorage.setItem('btdv-accent', accent.value)
  }
  applyTheme()

  function toggleTheme() {
    theme.value = theme.value === 'dark' ? 'light' : 'dark'
    applyTheme()
  }
  function setAccent(value: string) {
    accent.value = value
    applyTheme()
  }

  /** Some backend errors already carry the code in the message (e.g. "5004 BLE …"); don't repeat it. */
  function errText(e: { code: number; message: string }) {
    const prefix = `${e.code} `
    return e.message.startsWith(prefix) ? e.message : `${prefix}${e.message}`
  }

  let toastId = 0
  function toast(kind: Toast['kind'], text: string, detail?: string) {
    // Auto-reconnect retries can report the same failure every few seconds; keep one.
    if (toasts.value.some((t) => t.kind === kind && t.text === text && t.detail === detail)) return
    const id = ++toastId
    toasts.value.push({ id, kind, text, detail })
    setTimeout(() => {
      toasts.value = toasts.value.filter((t) => t.id !== id)
    }, kind === 'err' ? 6500 : 3500)
  }

  function pushEvent(ev: LogEvent) {
    events.value.unshift(ev)
    if (events.value.length > MAX_EVENTS) events.value.length = MAX_EVENTS
  }

  function param(id: string): ParamMeta | undefined {
    return table.value?.params.find((p) => p.id === id)
  }

  /** Display name for a chart series: parameter table first, then the sealed telemetry table. */
  const channelNames = computed<Record<string, string>>(() => {
    const map: Record<string, string> = {}
    for (const channel of telemetryMeta.value) {
      for (const s of channel.series) map[s.id] = s.unit ? `${s.name} (${s.unit})` : s.name
      if (channel.error) map[channel.error.id] = channel.error.unit ? `${channel.error.name} (${channel.error.unit})` : channel.error.name
    }
    return map
  })
  function channelLabel(id: string) {
    return param(id)?.displayName ?? channelNames.value[id] ?? id
  }
  /** 状态栏「状态 · 原因」；未知原因码由后端给出「原因码 0xNN」，不当作错误. */
  const stateWithReason = computed(() => {
    const base = stateLabel.value
    const reason = stateReason.value
    return reason && reason.code !== 0 ? `${base} · ${reason.label}` : base
  })

  function appendSample(id: string, value: number, illegalFlag: boolean, tickMs: number) {
    let s = series[id]
    if (!s) {
      s = reactive({ t: [], v: [], illegal: [] }) as ChannelSeries
      series[id] = s
      if (!channels.value.includes(id)) channels.value.push(id)
    }
    const t = tickMs / 1000
    if (s.t.length && t < s.t[s.t.length - 1]) {
      // Device tick restarted (power cycle / reconnect): start a fresh trace.
      s.t.length = 0
      s.v.length = 0
      s.illegal.length = 0
    }
    s.t.push(t)
    s.v.push(value)
    s.illegal.push(illegalFlag)
    // Trim in blocks. `splice(0, 1)` on a Vue reactive array walks every remaining element
    // through the Proxy traps; with real firmware (~450 samples/s) one splice per sample is
    // enough to saturate the main thread. One trim per TRIM_CHUNK samples is amortised.
    if (s.t.length > MAX_POINTS + TRIM_CHUNK) {
      s.t.splice(0, TRIM_CHUNK)
      s.v.splice(0, TRIM_CHUNK)
      s.illegal.splice(0, TRIM_CHUNK)
    }
  }

  function handleEvent(ev: ServerEvent | { type: 'ws_open' } | { type: 'ws_close' }) {
    switch (ev.type) {
      case 'hello':
        // Sealed display tables (R14): channel names/units and reason-code labels.
        if (ev.telemetry) telemetryMeta.value = ev.telemetry
        if (ev.reasons) reasons.value = ev.reasons
        break
      case 'state_reason':
        // Reason codes are display data, not error codes (appendix A v1.2 §5.2.1).
        stateReason.value = { code: ev.reason, label: ev.label }
        pushEvent({ t: Date.now(), type: 'state', text: `状态 ${ev.state} · ${ev.label}` })
        break
      case 'ws_open':
        wsOpen.value = true
        void bootstrap()
        break
      case 'ws_close':
        wsOpen.value = false
        break
      case 'link':
        pushEvent({ t: Date.now(), type: 'link', text: ev.connected ? `链路已连接：${ev.name}` : '链路已断开' })
        if (!ev.connected) stateReason.value = null
        void refresh()
        break
      case 'device_state':
        pushEvent({ t: Date.now(), type: 'state', text: `设备状态：${ev.label}` })
        if (status.value) {
          status.value.state = ev.state
          status.value.stateLabel = ev.label
        }
        // A heartbeat/state push that leaves the fault state invalidates the last reason;
        // otherwise the banner would keep showing e.g. "空闲 · 电机过流".
        if (ev.state !== 'fault') stateReason.value = null
        break
      case 'notice':
        pushEvent({ t: Date.now(), type: 'notice', text: ev.message, code: ev.code, action: ev.action })
        toast(ev.code >= 4000 ? 'err' : 'info', ev.message, ev.action)
        break
      case 'frame_error':
        pushEvent({ t: Date.now(), type: 'frame_error', text: ev.message, code: ev.code, action: ev.action })
        break
      case 'frame':
        frames.value.unshift({
          t: Date.now(),
          type: ev.dir === 'inject' ? 'inject' : 'frame',
          text: `${ev.len} B`,
          hex: ev.hex,
        })
        if (frames.value.length > 300) frames.value.length = 300
        break
      case 'telemetry':
        telemetryTicks.value.push(Date.now())
        // Keep ≥ 5 s of ticks for the Hz readout, but trim in blocks (see appendSample).
        if (telemetryTicks.value.length > 1200) telemetryTicks.value.splice(0, 600)
        for (const s of ev.samples) appendSample(s.id, s.value, s.illegal, ev.tickMs)
        if (status.value) {
          // Only real parameter ids belong in the parameter value map; telemetry channels
          // (`ch01.f0`, `ch0xNN.fK`, `ch01.err`) live in `series`/`channels` only.
          for (const s of ev.samples) if (param(s.id)) status.value.values[s.id] = s.value
        }
        break
      case 'transaction':
        lastWrite.value = { id: ev.paramId, ms: ev.elapsedMs, ok: ev.applied, at: Date.now() }
        pushEvent({
          t: Date.now(),
          type: 'transaction',
          text: `${ev.paramId} = ${ev.requested} → ${ev.applied ? '已生效' : ev.message}`,
          code: ev.code,
        })
        if (ev.applied) toast('ok', `${ev.paramId} 已下发，回读 ${ev.readback ?? '—'}`)
        else toast('err', `${ev.paramId} 未生效`, ev.message)
        break
      case 'batch':
        lastBatch.value = {
          group: ev.group,
          items: [],
          applied: ev.applied,
          failed: ev.failed,
          partial: ev.partial,
          stoppedAt: ev.stoppedAt,
          versionBumped: ev.versionBumped,
          psetVersion: ev.psetVersion,
          elapsedMs: ev.elapsedMs,
        }
        pushEvent({
          t: Date.now(),
          type: 'batch',
          text: `整组下发 ${ev.applied} 成功 / ${ev.failed} 失败${ev.partial ? `（停在 ${ev.stoppedAt}）` : ''}${
            ev.versionBumped ? `，版本 → ${ev.psetVersion}` : ''
          }`,
        })
        void refresh()
        break
      case 'calib':
        if (ev.timedOut) {
          calib.value = { phase: 'timeout' }
          toast('err', '零偏校准超时（10 s）', '设备未上报完成帧，请检查固件')
        } else if (ev.result === 0) {
          calib.value = { phase: 'done', result: ev.result, mask: ev.mask }
          toast('ok', '零偏校准完成', `掩码 ${ev.mask}`)
        } else {
          calib.value = { phase: 'timeout', result: ev.result, mask: ev.mask }
          toast('err', '零偏校准失败', `结果码 ${ev.result}`)
        }
        break
      case 'reset':
        pushEvent({ t: Date.now(), type: 'reset', text: '字节解析器已重置' })
        break
      default:
        break
    }
  }

  async function bootstrap() {
    const t = await request<ModelTable>('config.table')
    if (t.ok) table.value = t.data
    const p = await request<Performance>('perf.get')
    if (p.ok) perf.value = p.data
    await refresh()
    await readAll(true)
  }

  async function refresh() {
    const r = await request<Status>('status')
    if (r.ok) status.value = r.data
    else if (r.error.code !== 5009) toast('err', r.error.message)
  }

  async function readAll(silent = false) {
    if (!connected.value) return
    const r = await request<ReadOutcome>('param.read_all', {}, 30_000)
    if (!r.ok) {
      if (!silent) toast('err', '读取参数失败', r.error.message)
      return
    }
    if (status.value) {
      status.value.values = { ...status.value.values, ...r.data.values }
      status.value.illegal = r.data.illegal
    }
    if (!silent) toast('ok', `已读取 ${Object.keys(r.data.values).length} 项参数`, `来源 ${r.data.source} · ${r.data.elapsedMs} ms`)
    pushEvent({ t: Date.now(), type: 'read', text: `全量读取 ${Object.keys(r.data.values).length} 项（${r.data.source}，${r.data.elapsedMs} ms）` })
  }

  async function withBusy<T>(label: string, fn: () => Promise<T>): Promise<T | null> {
    busy.value = label
    try {
      return await fn()
    } finally {
      busy.value = null
    }
  }

  async function writeParam(id: string, value: number): Promise<WriteOutcome | null> {
    return withBusy(`write:${id}`, async () => {
      const r = await request<WriteOutcome>('param.write', { id, value }, 5000)
      if (!r.ok) {
        toast('err', `${id} 下发被拒绝`, errText(r.error))
        return null
      }
      await refresh()
      return r.data
    })
  }

  async function writeGroup(group: string, valuesToWrite: Record<string, number>): Promise<BatchOutcome | null> {
    return withBusy(`group:${group}`, async () => {
      const r = await request<BatchOutcome>('param.write_group', { group, values: valuesToWrite }, 60_000)
      if (!r.ok) {
        toast('err', `${group} 下发失败`, errText(r.error))
        return null
      }
      lastBatch.value = r.data
      await refresh()
      return r.data
    })
  }

  /** Read one parameter (used by the servo view to refresh one slot without a full sweep). */
  async function readParam(id: string, silent = false): Promise<number | null> {
    const r = await request<{ id: string; value: number; illegal: boolean }>('param.read', { id }, 5000)
    if (!r.ok) {
      if (!silent) toast('err', `${id} 读取失败`, errText(r.error))
      return null
    }
    if (status.value) {
      status.value.values = { ...status.value.values, [id]: r.data.value }
      if (r.data.illegal) {
        if (!status.value.illegal.includes(id)) status.value.illegal = [...status.value.illegal, id]
      } else {
        status.value.illegal = status.value.illegal.filter((x) => x !== id)
      }
    }
    return r.data.value
  }

  /** Servo debug batch: all visible slots go out in one action, with a per-slot result. */
  async function sendServos(items: { index: number; angle: number }[]): Promise<ServoOutcome | null> {
    return withBusy('servo', async () => {
      const r = await request<ServoOutcome>('servo.set', { servos: items }, 60_000)
      if (!r.ok) {
        toast('err', '舵机下发失败', errText(r.error))
        return null
      }
      lastServo.value = r.data
      await refresh()
      const firstBad = r.data.servos.find((s) => !(s.result === 'applied' && s.readbackOk))
      if (!firstBad) {
        toast('ok', `已下发 ${r.data.applied} 路舵机`, `${r.data.elapsedMs} ms`)
      } else {
        toast(
          'err',
          `舵机下发 ${r.data.applied}/${r.data.servos.length} 路生效`,
          `${firstBad.paramId}：${firstBad.message}`,
        )
      }
      return r.data
    })
  }

  async function diffNow(): Promise<DiffReport | null> {
    return withBusy('diff', async () => {
      const r = await request<DiffReport>('param.diff', {}, 40_000)
      if (!r.ok) {
        toast('err', '回读差异失败', errText(r.error))
        return null
      }
      diff.value = r.data
      return r.data
    })
  }

  async function adopt(ids: string[]) {
    const r = await request<{ adopted: { id: string; value: number }[] }>('param.adopt_device', { ids })
    if (!r.ok) {
      toast('err', '采用设备值失败', r.error.message)
      return
    }
    toast('ok', `已采用 ${r.data.adopted.length} 项设备值`)
    await refresh()
    await diffNow()
  }

  async function applyDiff(valuesToWrite: Record<string, number>) {
    const r = await writeGroup('diff', valuesToWrite)
    if (r) await diffNow()
  }

  async function createSet(name: string) {
    const r = await request<{ name: string; version: number }>('pset.create', { name })
    if (!r.ok) {
      toast('err', '新建参数集失败', errText(r.error))
      return false
    }
    toast('ok', `已新建参数集「${r.data.name}」`, `版本 ${r.data.version}`)
    await refresh()
    return true
  }

  async function renameSet(name: string) {
    const r = await request<{ name: string }>('pset.rename', { name })
    if (!r.ok) {
      toast('err', '重命名失败', r.error.message)
      return false
    }
    toast('ok', `参数集已更名为「${r.data.name}」`)
    await refresh()
    return true
  }

  async function resetLocal() {
    const ok = await askConfirm({
      title: '恢复出厂（仅本地）',
      lines: [
        { label: '影响范围', value: '本地参数集恢复为参数表默认值，版本重置为 1' },
        { label: '设备参数', value: '不会改变' },
      ],
      okText: '确认恢复',
      danger: true,
    })
    if (!ok) return
    const r = await request<{ reset: boolean }>('pset.reset_local')
    if (!r.ok) {
      toast('err', '恢复出厂失败', r.error.message)
      return
    }
    toast('ok', '本地参数集已恢复默认值', '版本 1')
    await refresh()
  }

  async function reconcile() {
    const r = await request<{ version: number }>('pset.reconcile')
    if (!r.ok) {
      toast('err', '版本对齐失败', r.error.message)
      return
    }
    toast('ok', `本地版本已对齐为 ${r.data.version}`)
    await refresh()
    await diffNow()
  }

  async function setRate(hz: number) {
    const r = await request<{ hz: number }>('report_rate.set', { hz })
    if (!r.ok) {
      toast('err', '上报频率设置失败', errText(r.error))
      return
    }
    toast('ok', `上报频率 ${r.data.hz} Hz`)
    await refresh()
  }

  async function calibrate(mask = 0x07) {
    calib.value = { phase: 'running', mask }
    const r = await request<{ status: string }>('calib.zero', { mask })
    if (!r.ok) {
      calib.value = { phase: 'idle' }
      toast('err', '零偏校准失败', errText(r.error))
      return
    }
    if (r.data.status === 'done') calib.value = { phase: 'done', mask }
  }

  async function saveFlash() {
    const ok = await askConfirm({
      title: '保存到设备 Flash',
      lines: [
        { label: '范围', value: '仅持久化参数（标定/结构类）' },
        { label: '运行参数', value: 'PID 等 RAM 参数不会写入 Flash（R10）' },
      ],
      okText: '保存',
      danger: false,
    })
    if (!ok) return
    const r = await request<{ saved: boolean }>('flash.save')
    if (!r.ok) {
      toast('err', '保存到 Flash 失败', errText(r.error))
      return
    }
    toast('ok', '已保存到设备 Flash')
  }

  async function listPorts() {
    const r = await request<PortInfo[]>('link.list_ports')
    if (r.ok) ports.value = r.data
    else toast('err', '串口枚举失败', r.error.message)
  }

  async function scanBle(timeoutMs = 4000) {
    bleScanning.value = true
    try {
      const r = await request<BleDeviceInfo[]>('link.scan_ble', { timeoutMs }, timeoutMs + 20_000)
      if (r.ok) bleDevices.value = r.data
      else toast('err', 'BLE 扫描失败', errText(r.error))
    } finally {
      bleScanning.value = false
    }
  }

  async function connectLink(kind: 'sim' | 'com' | 'ble', target?: string) {
    const payload = kind === 'ble' ? { kind, target } : { kind, port: target }
    // BLE: adapter + scan + connect + service discovery can take well over 30 s on a cold radio.
    const timeout = kind === 'ble' ? 60_000 : 30_000
    const r = await request<{ status: string }>('link.connect', payload, timeout)
    if (!r.ok) {
      toast('err', '连接失败', errText(r.error))
      return false
    }
    await refresh()
    return true
  }

  async function disconnectLink() {
    await request('link.disconnect')
    await refresh()
  }

  /** Device presets live in the config dir, not localStorage (the port changes on relaunch). */
  async function getDevicePresets(): Promise<DevicePreset[] | null> {
    const r = await request<DevicePreset[]>('device.presets.get')
    if (!r.ok) {
      toast('err', '读取启动项失败', errText(r.error))
      return null
    }
    return r.data
  }
  async function setDevicePresets(list: DevicePreset[]): Promise<boolean> {
    const r = await request<{ saved: number }>('device.presets.set', { presets: list })
    if (!r.ok) {
      toast('err', '保存启动项失败', errText(r.error))
      return false
    }
    return true
  }

  /** Settings → 设备快捷启动: restart the backend for another model/link and follow it. */
  const relaunching = ref(false)
  async function relaunchDevice(p: { model: string; kind: 'sim' | 'com' | 'ble'; target?: string }) {
    if (relaunching.value) return false
    relaunching.value = true
    try {
      const r = await request<{ url: string; pid: number }>('device.relaunch', p, 20_000)
      if (!r.ok) {
        toast('err', '启动设备失败', errText(r.error))
        return false
      }
      const url = r.data.url
      // The old backend answers first, then exits; the replacement waits for its PID.
      // Poll until it answers, then let the new origin set its own token cookie.
      const deadline = Date.now() + 20_000
      let ready = false
      while (Date.now() < deadline) {
        try {
          await fetch(url, { mode: 'no-cors', cache: 'no-store' })
          ready = true
          break
        } catch {
          await new Promise((resolve) => setTimeout(resolve, 300))
        }
      }
      if (!ready) {
        toast('err', '启动超时', '新后端未在 20 s 内就绪；查看 logs/daemon.relaunch.err.log')
        return false
      }
      location.replace(url)
      return true
    } finally {
      relaunching.value = false
    }
  }

  async function savePerf(next: Performance) {
    const r = await request<{ perf: Performance; notes: string[] }>('perf.set', { data: next })
    if (!r.ok) {
      toast('err', '保存性能设置失败', r.error.message)
      return
    }
    perf.value = r.data.perf
    toast('ok', '性能设置已保存', r.data.notes.length ? r.data.notes.join('；') : undefined)
  }

  function askConfirm(opts: {
    title: string
    lines: { label: string; value: string }[]
    okText?: string
    danger?: boolean
  }): Promise<boolean> {
    confirmState.value = {
      title: opts.title,
      lines: opts.lines,
      okText: opts.okText ?? '确认',
      danger: opts.danger ?? false,
    }
    return new Promise((resolve) => {
      confirmResolve = resolve
    })
  }

  function resolveConfirm(ok: boolean) {
    confirmState.value = null
    confirmResolve?.(ok)
    confirmResolve = null
  }

  function start() {
    onEvent(handleEvent)
    const token = new URLSearchParams(location.search).get('token')
    connect()
    // The cookie is set by the page response; keep the one-time token out of history/address bar.
    if (token) history.replaceState(null, '', location.pathname + location.hash)
  }

  function stop() {
    close()
  }

  return {
    wsOpen,
    connected,
    isOpen,
    status,
    table,
    perf,
    events,
    frames,
    toasts,
    series,
    channels,
    busy,
    lastBatch,
    diff,
    calib,
    ports,
    bleDevices,
    bleScanning,
    scanBle,
    downsample,
    setDownsample,
    lastWrite,
    telemetryHz,
    reasons,
    telemetryMeta,
    stateReason,
    stateWithReason,
    channelLabel,
    confirmState,
    theme,
    accent,
    state,
    stateLabel,
    pset,
    params,
    groups,
    values,
    illegal,
    uid,
    reportHz,
    start,
    stop,
    refresh,
    readAll,
    writeParam,
    writeGroup,
    sendServos,
    lastServo,
    readParam,
    diffNow,
    adopt,
    applyDiff,
    createSet,
    renameSet,
    resetLocal,
    reconcile,
    setRate,
    calibrate,
    saveFlash,
    listPorts,
    connectLink,
    disconnectLink,
    relaunchDevice,
    relaunching,
    getDevicePresets,
    setDevicePresets,
    savePerf,
    toggleTheme,
    setAccent,
    askConfirm,
    resolveConfirm,
    toast,
    param,
  }
})
