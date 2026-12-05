import { computed, reactive, ref } from 'vue'
import { defineStore } from 'pinia'
import { isTriggerParam, pulseApprovalStillValid, reusableValues, type PulseContext } from '../utils/command-safety'
import { close, connect, isOpen, onEvent, request } from '../api/ws'
import {
  CAP_CHASSIS_DIFF,
  CAP_CHASSIS_MECANUM,
  CAP_ESTOP,
  CAP_MOTOR_CTRL,
  CAP_SERVO_CTRL,
  CMD_CHASSIS_MOVE,
  CMD_ESTOP,
  CMD_MOTOR_CTRL,
  CMD_SERVO_CTRL,
} from '../types/protocol'
import type {
  ActionView,
  AutotuneCommitResult,
  AutotuneStartReq,
  AutotuneStatusView,
  BatchOutcome,
  BleDeviceInfo,
  ChassisMoveReq,
  DevicePreset,
  DiffReport,
  LatencyView,
  ModelTable,
  MotorCtrlReq,
  ParamMeta,
  ParamSetInfo,
  Performance,
  PortInfo,
  ProfileView,
  ReadOutcome,
  ReasonEntry,
  ServerEvent,
  ServoCtrlReq,
  ServoOutcome,
  Status,
  TelemetryChannelMeta,
  TelemetryMetaChannel,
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
const MAX_SERIES = 64
const MAX_TOASTS = 8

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
  /** R24: down-sampling is on by default, while an explicit local choice takes precedence. */
  const downsample = ref(localStorage.getItem('btdv-downsample') !== '0')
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
  let confirmSafety = 0

  const theme = ref(localStorage.getItem('btdv-theme') ?? 'light')
  const accent = ref(localStorage.getItem('btdv-accent') ?? 'cyan')

  /* ── v1.3 platform state ─────────────────────────────────────────────────────────────── */
  /** HELLO-negotiated capability bitmap; the ONLY gate for `0x31..0x34` (contract rule 1). */
  const caps = ref(0)
  const deviceModel = ref('')
  /** `true` on v1.2 / malformed HELLO tail: render v1.2 mode, estop visible but disabled. */
  const capsFallback = ref(false)
  const capsWarning = ref<string | null>(null)
  const profile = ref<ProfileView | null>(null)
  const linkType = ref<'serial' | 'ble' | 'mock' | null>(null)
  const linkName = ref('')
  /** v1.3 `telemetry_meta` channels (Profile wins over the sealed `<model>.json` table). */
  const telemetryMetaV13 = ref<TelemetryMetaChannel[]>([])
  const lastAction = ref<ActionView | null>(null)
  const motionReports = ref<{ serial: number; state: number; reason: number }[]>([])
  // Monotonic across reconnects: stale playback must never resume after a safety stop.
  const safetyGeneration = ref(0)
  const latency = ref<LatencyView & { cmd: number }>({
    cmd: 0,
    pingRttMs: null,
    sentToAckMs: null,
    ackToMotionMs: null,
    sentToMotionMs: null,
  })
  const estop = ref<{ source: 'host' | 'device'; reason: number; reasonLabel: string; atMs: number } | null>(null)

  /** Channel → (setpoint, measured, error) ids, from `telemetry_meta` / Profile field kinds. */
  const errorPairMap = computed(() => {
    const map = new Map<number, { target: string; measured: string; out: string }>()
    const add = (ch: number, series: { id: string; kind: string | null }[]) => {
      if (map.has(ch)) return
      const sp = series.find((s) => s.kind === 'setpoint')
      const me = series.find((s) => s.kind === 'measured')
      if (sp && me) map.set(ch, { target: sp.id, measured: me.id, out: `${me.id}.err` })
    }
    for (const c of telemetryMetaV13.value) add(c.ch, c.series.map((s) => ({ id: s.id, kind: s.kind ?? null })))
    for (const c of profile.value?.telemetryChannels ?? []) add(c.ch, c.fields.map((f) => ({ id: f.key, kind: f.kind })))
    return map
  })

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

  /** v1.3 action layer available (caps negotiated, not a v1.2 fallback). */
  const v13Ready = computed(() => !capsFallback.value && caps.value > 0)
  function capsHas(bit: number): boolean {
    return (caps.value & bit) !== 0
  }
  /** Capability gate for a wire command byte; `caps = 0` ⇒ always false (rule 1). */
  function capsAllow(cmd: number): boolean {
    if (cmd === CMD_CHASSIS_MOVE) return capsHas(CAP_CHASSIS_DIFF) || capsHas(CAP_CHASSIS_MECANUM)
    if (cmd === CMD_ESTOP) return capsHas(CAP_ESTOP)
    if (cmd === CMD_MOTOR_CTRL) return capsHas(CAP_MOTOR_CTRL)
    if (cmd === CMD_SERVO_CTRL) return capsHas(CAP_SERVO_CTRL)
    return false
  }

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
  const toastTimers = new Map<number, ReturnType<typeof setTimeout>>()
  function toast(kind: Toast['kind'], text: string, detail?: string) {
    // Auto-reconnect retries can report the same failure every few seconds; keep one.
    if (toasts.value.some((t) => t.kind === kind && t.text === text && t.detail === detail)) return
    const id = ++toastId
    toasts.value.push({ id, kind, text, detail })
    while (toasts.value.length > MAX_TOASTS) {
      const removed = toasts.value.shift()
      if (!removed) break
      const timer = toastTimers.get(removed.id)
      if (timer !== undefined) {
        clearTimeout(timer)
        toastTimers.delete(removed.id)
      }
    }
    const timer = setTimeout(() => {
      toastTimers.delete(id)
      toasts.value = toasts.value.filter((t) => t.id !== id)
    }, kind === 'err' ? 6500 : 3500)
    toastTimers.set(id, timer)
  }

  function clearToastTimers() {
    for (const timer of toastTimers.values()) clearTimeout(timer)
    toastTimers.clear()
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
      if (channels.value.length >= MAX_SERIES) {
        const oldest = channels.value.shift()
        if (oldest) delete series[oldest]
      }
      s = reactive({ t: [], v: [], illegal: [] }) as ChannelSeries
      series[id] = s
      channels.value.push(id)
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
        // v1.3 HELLO tail; a missing `caps` means v1.2 or a malformed tail ⇒ fallback mode.
        caps.value = ev.caps ?? 0
        deviceModel.value = ev.deviceModel ?? ''
        capsFallback.value = ev.capsFallback ?? ev.caps == null
        capsWarning.value = ev.capsWarning ?? null
        if (ev.profile !== undefined) profile.value = ev.profile
        if (capsFallback.value) {
          pushEvent({
            t: Date.now(),
            type: 'notice',
            text: '固件为 v1.2 或 HELLO 尾部异常：按兼容模式渲染，急停按钮置灰',
            code: null,
          })
        }
        break
      case 'state_reason':
        // Reason codes are display data, not error codes (appendix A v1.2 §5.2.1).
        stateReason.value = { code: ev.reason, label: ev.label }
        motionReports.value.push({ serial: (motionReports.value[motionReports.value.length - 1]?.serial ?? 0) + 1, state: ev.state, reason: ev.reason })
        if (motionReports.value.length > 64) motionReports.value.splice(0, motionReports.value.length - 64)
        if (ev.reason !== 0) safetyGeneration.value++
        pushEvent({ t: Date.now(), type: 'state', text: `状态 ${ev.state} · ${ev.label}` })
        break
      case 'ws_open':
        wsOpen.value = true
        void bootstrap()
        break
      case 'ws_close':
        safetyGeneration.value++
        wsOpen.value = false
        break
      case 'link':
        pushEvent({ t: Date.now(), type: 'link', text: ev.connected ? `链路已连接：${ev.name}` : '链路已断开' })
        if (!ev.connected) {
          safetyGeneration.value++
          stateReason.value = null
        }
        // v1.3 transport identity — display verbatim, never guess.
        if (ev.linkType !== undefined) linkType.value = ev.linkType
        if (ev.linkName !== undefined) linkName.value = ev.linkName
        if (!ev.connected) {
          linkType.value = null
          linkName.value = ''
        }
        void refresh()
        if (ev.connected) void loadProfile()
        break
      case 'device_state':
        if (ev.state === 'fault' || ev.state === 'disconnected') safetyGeneration.value++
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
        // Frontend-computed PID error = setpoint − measured (never on the wire).
        if (ev.ch != null) {
          const pair = errorPairMap.value.get(ev.ch)
          if (pair) {
            let tgt: number | undefined
            let meas: number | undefined
            for (const s of ev.samples) {
              if (s.id === pair.target) tgt = s.value
              if (s.id === pair.measured) meas = s.value
            }
            if (tgt != null && meas != null) appendSample(pair.out, tgt - meas, false, ev.tickMs)
          }
        }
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
          text: `${ev.paramId} = ${ev.requested} → ${ev.applied ? (isTriggerParam(ev.paramId) ? '命令已接受（非物理完成）' : '期望值回读一致') : ev.message}`,
          code: ev.code,
        })
        if (ev.applied) {
          toast('ok', isTriggerParam(ev.paramId) ? `${ev.paramId} 命令已接受` : `${ev.paramId} 期望值回读 ${ev.readback ?? '—'}`, ev.message)
        } else toast('err', `${ev.paramId} 未确认或被拒绝`, ev.message)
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
      case 'action': {
        // Any `0x31..0x34` final result, including a device-side estop the UI did not send.
        const a = ev as ActionView & { type: 'action' }
        lastAction.value = a
        if (a.ok && (a.cmd === CMD_MOTOR_CTRL || a.cmd === CMD_CHASSIS_MOVE) && a.mode === 0) safetyGeneration.value++
        const label = `0x${a.cmd.toString(16).padStart(2, '0')}`
        if (a.unconfirmed) {
          // Non-idempotent timeout: report "may have executed", never "failed".
          pushEvent({ t: Date.now(), type: 'action', text: `${label} 未确认，可能已执行`, code: a.result })
        } else if (a.ok) {
          pushEvent({ t: Date.now(), type: 'action', text: `${label} 已接受（ACK，不代表动作完成）`, code: 0 })
        } else {
          pushEvent({ t: Date.now(), type: 'action', text: `${label} 被拒绝`, code: a.result })
        }
        break
      }
      case 'latency':
        latency.value = {
          cmd: ev.cmd,
          pingRttMs: ev.pingRttMs,
          sentToAckMs: ev.sentToAckMs,
          ackToMotionMs: ev.ackToMotionMs,
          sentToMotionMs: ev.sentToMotionMs,
        }
        break
      case 'estop':
        safetyGeneration.value++
        // Only latched stops reach this event (soft 0x07 is filtered by the host). A fault
        // (0x10..0x12) is a latch too, but the bar must not call it a plain estop.
        estop.value = { source: ev.source, reason: ev.reason, reasonLabel: ev.reasonLabel, atMs: Date.now() }
        {
          const kind = ev.reason >= 0x10 ? '故障锁存' : '急停'
          const source = ev.source === 'host' ? '上位机' : '设备上报'
          pushEvent({ t: Date.now(), type: 'notice', text: `${kind}（${source}）：${ev.reasonLabel}`, code: ev.reason })
          toast('err', `${kind}：${ev.reasonLabel}`, ev.source === 'device' ? '设备上报，运动已锁存' : '上位机触发')
        }
        break
      case 'profile':
        profile.value = ev
        // Handshake completion is what makes the negotiated caps available; re-read the
        // status snapshot so a page opened before HELLO leaves v1.2 fallback immediately.
        void refresh()
        break
      case 'telemetry_meta':
        telemetryMetaV13.value = ev.channels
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
    if (r.ok) {
      status.value = r.data
      syncCapsFromStatus(r.data)
    } else if (r.error.code !== 5009) toast('err', r.error.message)
  }

  /**
   * The WS `hello` event is sent when the socket opens. If the device handshake finishes
   * afterwards (opening the page during auto-connect), that first hello carries the generic
   * v1.2 profile (`caps = 0`) and no later event re-sends the capability bits — the profile
   * panel updates but the v1.2 banner stays stuck. `status.hello` is the session's negotiated
   * HELLO, so it is the authority for this sync.
   */
  function syncCapsFromStatus(s: Status) {
    if (!s.hello) return
    caps.value = s.hello.caps ?? 0
    capsFallback.value = s.hello.capsFallback ?? s.hello.caps == null
    deviceModel.value = s.hello.deviceModel ?? ''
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
    if (busy.value) {
      toast('info', '已有参数操作进行中', '等待本次操作完成后再人工发起；不会排队重放。')
      return null
    }
    busy.value = label
    try {
      return await fn()
    } finally {
      busy.value = null
    }
  }

  async function writeParam(
    id: string,
    value: number,
    stillActive: () => boolean = () => true,
  ): Promise<WriteOutcome | null> {
    if (isTriggerParam(id)) {
      if (!stillActive() || !connected.value || busy.value || (id === 'LIFT_ZERO' && state.value !== 'idle')) {
        toast('err', `${id} 未发送`, '需要当前页面和设备在线、无其他参数操作；LIFT_ZERO 还要求设备处于空闲。')
        return null
      }
      const pulseContext: PulseContext = {
        generation: safetyGeneration.value,
        uid: uid.value,
        connected: connected.value,
        busy: !!busy.value,
        state: state.value,
        active: stillActive(),
      }
      const confirmed = await askConfirm({
        title: id === 'ESTOP_RESET' ? '显式复位急停 / 故障锁存' : '显式设置升降坐标零点',
        lines: [
          { label: '命令', value: `${id} = ${value}` },
          { label: '确认', value: id === 'ESTOP_RESET' ? '请先排除故障并确认现场安全；不会自动恢复之前的运动。' : '将当前位置作为零点；请先确认机械位置安全。' },
        ],
        okText: '确认执行一次',
        danger: true,
      })
      if (!confirmed) return null
      const currentPulseContext: PulseContext = {
        generation: safetyGeneration.value,
        uid: uid.value,
        connected: connected.value,
        busy: !!busy.value,
        state: state.value,
        active: stillActive(),
      }
      if (!pulseApprovalStillValid(id, pulseContext, currentPulseContext)) {
        toast('err', `${id} 已取消`, '确认期间设备或安全状态已变化；请重新检查后再发起。')
        return null
      }
      safetyGeneration.value++
    }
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
      const r = await request<BatchOutcome>('param.write_group', { group, values: reusableValues(valuesToWrite) }, 60_000)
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
    // A second dialog must not replace the first command's unresolved confirmation.
    if (confirmState.value) return Promise.resolve(false)
    confirmSafety = safetyGeneration.value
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
    confirmResolve?.(ok && confirmSafety === safetyGeneration.value)
    confirmResolve = null
  }

  function cancelConfirmFor(titlePrefixes: string[]) {
    const title = confirmState.value?.title
    if (title && titlePrefixes.some((prefix) => title.startsWith(prefix))) resolveConfirm(false)
  }

  /* ── v1.3 action layer ─────────────────────────────────────────────────────────────── */

  /**
   * The single send point for `0x31..0x34`. Capability-gated by `capsAllow`; a missing
   * capability returns `2008` (or `3002` in v1.2 fallback) and the frame is never sent
   * (WS contract §4 rule 1). Non-idempotent timeouts report "unconfirmed", never retry.
   */
  async function sendAction(
    name: string,
    cmd: number,
    payload: Record<string, unknown>,
    timeoutMs = 5000,
  ): Promise<ActionView | null> {
    if (!connected.value) {
      toast('err', '未连接设备', '请先在「设置 → 链路」连接')
      return null
    }
    if (!capsAllow(cmd)) {
      // `2004 REJECT_UNSUPPORTED_PARAM` is the one existing code meaning "the firmware lacks this
      // capability" — the same code the backend returns for this request, so the operator never
      // sees two different numbers for one refusal (contract §4 修正 1).
      const code = 2004
      pushEvent({
        t: Date.now(),
        type: 'notice',
        text: `能力位不支持 0x${cmd.toString(16)}，已拒绝下发`,
        code,
        action: '检查固件能力位与 HELLO 协商',
      })
      toast(
        'info',
        '当前固件不支持该动作',
        `${capsFallback.value ? '设备为 v1.2 兼容模式（HELLO 无能力位尾部）' : '未协商到对应能力位'}（${code}），已拒绝`,
      )
      return null
    }
    const r = await request<ActionView>(name, payload, timeoutMs)
    if (!r.ok) {
      toast('err', `${name} 未确认`, `${errText(r.error)}；如果设备已接收，动作可能已执行。不会自动重发，请人工确认现场。`)
      return null
    }
    lastAction.value = r.data
    if (!r.data.ok && !r.data.unconfirmed) {
      const hint = r.data.result === 4 ? '状态未就绪或故障锁存；检查设备后人工重新发起。'
        : r.data.result === 9 ? '设备忙或参数尚在提交 / 恢复；等待就绪后人工重新发起。'
        : r.data.message ?? '检查设备状态后人工确认。'
      toast('err', `${name} 被设备拒绝（${r.data.result}）`, `${hint} 不会自动重发运动。`)
    }
    return r.data
  }

  /** Idempotent emergency stop (`0x31`): highest priority, up to 5 resends; never "fails". */
  async function estopSend(): Promise<ActionView | null> {
    safetyGeneration.value++
    const a = await sendAction('estop', CMD_ESTOP, {}, 3000)
    if (a?.unconfirmed) toast('err', '急停未确认，可能已执行', '设备无应答，请人工确认现场')
    else if (a?.ok) toast('ok', '急停已下发')
    return a
  }

  function motorCtrl(req: MotorCtrlReq) {
    return sendAction('motor.ctrl', CMD_MOTOR_CTRL, { ...req }, Math.max(3000, (req.timeoutMs || 0) + 2000))
  }
  function servoCtrl(req: ServoCtrlReq) {
    return sendAction('servo.ctrl', CMD_SERVO_CTRL, { ...req }, 3000)
  }
  function chassisMove(req: ChassisMoveReq) {
    return sendAction('chassis.move', CMD_CHASSIS_MOVE, { ...req }, Math.max(3000, (req.timeoutMs || 0) + 2000))
  }

  async function loadProfile(): Promise<ProfileView | null> {
    const r = await request<ProfileView>('profile.get')
    if (!r.ok) return null
    profile.value = r.data
    return r.data
  }

  async function subscribeTelemetry(channels: number[], reportHz?: number) {
    const payload: Record<string, unknown> = { channels }
    if (reportHz != null) payload.reportHz = reportHz
    const r = await request<{ channels: number[]; reportHz: number; epoch: number }>('telemetry.subscribe', payload)
    if (!r.ok) {
      toast('err', '遥测订阅失败', errText(r.error))
      return null
    }
    await refresh()
    return r.data
  }

  /** AutoTuner progress (1 Hz poll of `autotune.status`). */
  const autotune = reactive<{
    runId: string | null
    phase: string
    round: number
    maxRounds: number
    fitted: { kp: number; ki: number; kd: number } | null
    lastOvershootPct: number | null
    polling: boolean
  }>({ runId: null, phase: 'idle', round: 0, maxRounds: 0, fitted: null, lastOvershootPct: null, polling: false })
  let autotuneTimer: ReturnType<typeof setInterval> | null = null

  function stopAutotunePolling() {
    if (autotuneTimer != null) {
      clearInterval(autotuneTimer)
      autotuneTimer = null
    }
    autotune.polling = false
  }
  function startAutotunePolling() {
    if (autotuneTimer != null) return
    autotune.polling = true
    const tick = async () => {
      const runId = autotune.runId
      if (!runId) return
      const r = await request<AutotuneStatusView>('autotune.status', { runId })
      if (!r.ok) {
        stopAutotunePolling()
        return
      }
      autotune.phase = r.data.phase
      autotune.round = r.data.round
      autotune.maxRounds = r.data.maxRounds
      // `fitted` may arrive as one triple (contract) or an array of `ParamFit` sessions.
      const raw = r.data.fitted
      const fit = Array.isArray(raw) ? raw[0] : raw
      autotune.fitted = fit ? { kp: fit.kp, ki: fit.ki, kd: fit.kd } : null
      autotune.lastOvershootPct = r.data.lastOvershootPct ?? null
      // Terminal phases (TunePhase snake_case): done / aborted; `idle` means not running.
      if (['done', 'aborted', 'idle'].includes(r.data.phase)) stopAutotunePolling()
    }
    autotuneTimer = setInterval(() => void tick(), 1000)
    void tick()
  }

  async function autotuneStart(req: AutotuneStartReq): Promise<string | null> {
    const r = await request<{ runId: string }>('autotune.start', { ...req })
    if (!r.ok) {
      toast('err', '启动整定失败', errText(r.error))
      return null
    }
    autotune.runId = r.data.runId
    autotune.phase = 'starting'
    autotune.round = 0
    autotune.maxRounds = profile.value?.autotune?.maxRounds ?? 0
    autotune.fitted = null
    autotune.lastOvershootPct = null
    startAutotunePolling()
    toast('ok', '自整定已启动', `runId ${r.data.runId}`)
    return r.data.runId
  }
  async function autotuneCancel() {
    const runId = autotune.runId
    if (!runId) return
    const r = await request<{ runId: string; stopped: boolean }>('autotune.cancel', { runId })
    if (!r.ok) {
      toast('err', '取消整定失败', errText(r.error))
      return
    }
    stopAutotunePolling()
    autotune.phase = 'cancelled'
    toast('info', '整定已取消', '本轮参数已回滚（仅 RAM）')
  }
  async function autotuneCommit(saveToFlash: boolean): Promise<AutotuneCommitResult | null> {
    const runId = autotune.runId
    if (!runId) return null
    const r = await request<AutotuneCommitResult>('autotune.commit', { runId, saveToFlash }, 20_000)
    if (!r.ok) {
      toast('err', '应用整定结果失败', errText(r.error))
      return null
    }
    toast('ok', saveToFlash ? '整定结果已应用并保存到 Flash' : '整定结果已写入 RAM', `共 ${r.data.applied.length} 组`)
    await refresh()
    return r.data
  }

  function dismissEstop() {
    estop.value = null
  }

  let unsubscribeEvents: (() => void) | null = null
  let started = false
  function start() {
    if (started) return
    started = true
    unsubscribeEvents = onEvent(handleEvent)
    const token = new URLSearchParams(location.search).get('token')
    connect()
    // The cookie is set by the page response; keep the one-time token out of history/address bar.
    if (token) history.replaceState(null, '', location.pathname + location.hash)
  }

  function stop() {
    started = false
    unsubscribeEvents?.()
    unsubscribeEvents = null
    close()
    stopAutotunePolling()
    clearToastTimers()
    toasts.value = []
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
    // ── v1.3 ──
    caps,
    deviceModel,
    capsFallback,
    capsWarning,
    profile,
    linkType,
    linkName,
    telemetryMetaV13,
    lastAction,
    motionReports,
    safetyGeneration,
    latency,
    estop,
    autotune,
    v13Ready,
    capsHas,
    capsAllow,
    estopSend,
    motorCtrl,
    servoCtrl,
    chassisMove,
    loadProfile,
    subscribeTelemetry,
    autotuneStart,
    autotuneCancel,
    autotuneCommit,
    dismissEstop,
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
    cancelConfirmFor,
    toast,
    param,
  }
})
