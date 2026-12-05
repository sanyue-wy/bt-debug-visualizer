<script setup lang="ts">
/**
 * Capability-driven workbench (v1.3).
 *
 * Everything rendered here is derived from `hello.profile` (`ProfileView`, a camelCase mirror
 * of `pdef::ActiveProfile`) and the `telemetry_meta` event: labels, units, channels, actuator
 * types and safety preconditions. There is deliberately no model name (e.g.
 * `example_car_warman39`) hard-coded anywhere.
 */
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { useDevice } from '../stores/device'
import LiveChart from '../components/LiveChart.vue'
import { uiMotorNum } from '../utils/ids'
import { RECORDED_REPLAY_DISABLED_REASON } from '../utils/command-safety'
import {
  CAP_CHASSIS_DIFF,
  CAP_CHASSIS_MECANUM,
  CAP_ESTOP,
  CAP_IMU_GYRO,
  CAP_LIFT_AXIS,
  CAP_MOTOR_CTRL,
  CAP_SERVO_CTRL,
} from '../types/protocol'

const dev = useDevice()

const CAP_LABEL: { bit: number; name: string }[] = [
  { bit: CAP_ESTOP, name: 'CAP_ESTOP' },
  { bit: CAP_MOTOR_CTRL, name: 'CAP_MOTOR_CTRL' },
  { bit: CAP_SERVO_CTRL, name: 'CAP_SERVO_CTRL' },
  { bit: CAP_CHASSIS_DIFF, name: 'CAP_CHASSIS_DIFF' },
  { bit: CAP_CHASSIS_MECANUM, name: 'CAP_CHASSIS_MECANUM' },
  { bit: CAP_IMU_GYRO, name: 'CAP_IMU_GYRO' },
  { bit: CAP_LIFT_AXIS, name: 'CAP_LIFT_AXIS' },
]

const profile = computed(() => dev.profile)
const capsChips = computed(() => CAP_LABEL.filter((c) => dev.capsHas(c.bit)).map((c) => c.name))

/* ── telemetry channels: Profile > sealed table > telemetry_meta event ────────────────── */

interface ChanField {
  key: string
  label: string
  unit: string
  displayUnit: string | null
  kind: string | null
}
interface ChanView {
  ch: number
  label: string
  fields: ChanField[]
}

const channels = computed<ChanView[]>(() => {
  const prof = profile.value?.telemetryChannels ?? []
  if (prof.length) {
    return prof.map((c) => ({
      ch: c.ch,
      label: c.label || c.name,
      fields: c.fields.map((f) => ({ key: f.key, label: f.label || f.key, unit: f.unit, displayUnit: f.displayUnit ?? null, kind: f.kind })),
    }))
  }
  const meta = dev.telemetryMetaV13
  if (meta.length) {
    return meta.map((c) => ({
      ch: c.ch,
      label: c.name,
      fields: c.series.map((s) => ({ key: s.id, label: s.name, unit: s.unit, displayUnit: s.displayUnit ?? null, kind: s.kind ?? null })),
    }))
  }
  return dev.telemetryMeta.map((c) => ({
    ch: c.ch,
    label: c.name,
    fields: c.series.map((s) => ({ key: s.id, label: s.name, unit: s.unit, displayUnit: null, kind: null })),
  }))
})

/** Channels the operator has subscribed to via `telemetry.subscribe` (starts empty). */
const subscribed = ref<number[]>([])
const channelBusy = ref(false)
async function toggleChannel(ch: number) {
  const next = subscribed.value.includes(ch) ? subscribed.value.filter((x) => x !== ch) : [...subscribed.value, ch]
  subscribed.value = next
  channelBusy.value = true
  try {
    await dev.subscribeTelemetry(next)
  } finally {
    channelBusy.value = false
  }
}

/* ── single-motor closed loop (error computed front-end: setpoint − measured) ─────────── */

const motors = computed(() => profile.value?.motors ?? [])
const activeMotorIdx = ref(0)
watch(
  motors,
  (list) => {
    if (activeMotorIdx.value >= list.length) activeMotorIdx.value = 0
  },
  { immediate: true },
)
const activeMotor = computed(() => motors.value[activeMotorIdx.value] ?? null)

/** The channel that carries a setpoint/measured pair — found by field kind, not by name. */
const loopChannel = computed<ChanView | null>(() => {
  for (const c of channels.value) {
    const hasSp = c.fields.some((f) => f.kind === 'setpoint')
    const hasMe = c.fields.some((f) => f.kind === 'measured')
    if (hasSp && hasMe) return c
  }
  return null
})

const loopIds = computed<string[]>(() => {
  const c = loopChannel.value
  if (!c) return []
  const sp = c.fields.find((f) => f.kind === 'setpoint')
  const me = c.fields.find((f) => f.kind === 'measured')
  if (!sp || !me) return []
  return [sp.key, me.key, `${me.key}.err`]
})
const loopSp = computed(() => loopChannel.value?.fields.find((f) => f.kind === 'setpoint') ?? null)
const loopMe = computed(() => loopChannel.value?.fields.find((f) => f.kind === 'measured') ?? null)

function lastOf(id: string | null): string {
  if (!id) return '—'
  const s = dev.series[id]
  if (!s || !s.v.length) return '—'
  const v = s.v[s.v.length - 1]
  return Number.isInteger(v) ? String(v) : v.toFixed(2)
}

/* ── chassis panel (mode buttons; displayUnit mm <-> cm) ──────────────────────────────── */

const chassisSupported = computed(() => dev.capsAllow(0x34))
const chassisProfile = computed(() => profile.value?.chassis ?? null)
const chassisModes = computed(() => chassisProfile.value?.modes ?? [])
const chassisKind = computed(() => chassisProfile.value?.kind ?? '—')

/** Chassis distance display unit, taken from the profile telemetry meta (never guessed). */
const distUnit = computed(() => {
  for (const c of channels.value) {
    for (const f of c.fields) {
      if (f.displayUnit && (f.unit === 'mm' || f.unit === 'cm')) return f.displayUnit
    }
  }
  return 'mm'
})
const distToWire = (v: number) => (distUnit.value === 'cm' ? v * 10 : v)

/**
 * `0x34` reuses **one** `value` field and **one** `speed` field across modes, but the quantity
 * differs: `mode 1/3` carries mm (distance) and mm/s, `mode 2` carries degrees (turn angle) and
 * deg/s. Both are therefore entered separately — a single "distance/speed" box would send a
 * distance as a turn angle, and the firmware answers `Accepted` either way.
 */
const chassis = reactive({ distance: distUnit.value === 'cm' ? 20 : 200, angle: 90, lineSpeed: 100, turnSpeed: 45, timeoutMs: 1000 })
watch(distUnit, (unit, previous) => {
  if (unit !== previous) chassis.distance *= unit === 'cm' ? 0.1 : 10
})
/** Chassis buttons are mutually exclusive and stay greyed until the previous action acked. */
const chassisPending = ref(false)
const chassisLock = computed(() => !chassisSupported.value || !dev.connected || chassisPending.value)

const maxSpeed = computed(() => chassisProfile.value?.maxSpeedMmps ?? 0)
const maxTurnDeg = computed(() => chassisProfile.value?.maxTurnDeg ?? 0)
/** The rotation envelope (`0x34` `speed` in deg/s); `null` = not declared by this profile. */
const rotateSpeed = computed(() => chassisProfile.value?.rotateSpeedDps ?? null)

const chassisValueFor = (mode: number) => (mode === 2 ? chassis.angle : distToWire(chassis.distance))
const chassisSpeedFor = (mode: number) => (mode === 2 ? chassis.turnSpeed : chassis.lineSpeed)

/**
 * A mode is sendable when the profile accepts it, the target is non-zero, and the envelope its
 * speed field needs is declared; a turn with no declared deg/s range stays disabled (fail-closed,
 * mirrors the gate).
 */
const chassisModeEnabled = (mode: number) => {
  if (mode === 0) return true
  if (!chassisModes.value.includes(mode)) return false
  // A moving command with a zero target is refused by the firmware (1 Range) and by the gate.
  if (chassisValueFor(mode) === 0) return false
  return mode === 2 ? rotateSpeed.value !== null : Boolean(chassisProfile.value?.speedMmps)
}

async function chassisMove(mode: number) {
  if (mode === 0) {
    if (chassisSupported.value && dev.connected) {
      await dev.chassisMove({ mode: 0, value: 0, speed: 0, timeoutMs: 0 })
    }
    return
  }
  if (chassisLock.value || !chassisModeEnabled(mode)) return
  chassisPending.value = true
  const step = {
    mode,
    value: chassisValueFor(mode),
    speed: chassisSpeedFor(mode),
    timeoutMs: chassis.timeoutMs,
  }
  try {
    const out = await dev.chassisMove(step)
    // Record protocol-accepted steps only; acceptance does not prove physical motion or stop.
    if (recording.value && out?.ok && !out.unconfirmed) {
      if (steps.value.length < MAX_MOTION_STEPS) steps.value.push({ ...step })
      if (steps.value.length >= MAX_MOTION_STEPS) {
        recording.value = false
        dev.toast('info', '运动录制已停止', `已达到 ${MAX_MOTION_STEPS} 步上限。删除或清空部分步骤后可继续录制。`)
      }
    }
  } finally {
    chassisPending.value = false
  }
}

/* ── motion record / replay (0x34 steps + 0x10 odometry) ───────────────────────────────── */

/** One recorded `0x34`; the odometry at record time is kept for the operator's reference. */
interface MotionStep {
  mode: number
  value: number
  speed: number
  timeoutMs: number
}
const recording = ref(false)
const steps = ref<MotionStep[]>([])
const MAX_MOTION_STEPS = 1000
let workbenchActive = true
onBeforeUnmount(() => {
  workbenchActive = false
  dev.cancelConfirmFor(['回放已录制运动', '显式复位急停', '显式设置升降坐标零点'])
})

/** Latest numeric sample of a series (null when nothing has arrived yet). */
function numOf(id: string): number | null {
  const s = dev.series[id]
  return s && s.v.length ? s.v[s.v.length - 1] : null
}
const odom = computed(() => ({
  x: numOf('odom_x_mm'),
  y: numOf('odom_y_mm'),
  yaw: numOf('yaw_deg'),
}))

/** XY trace from the 0x10 odometry series, scaled into a 320×220 view box. */
const trace = computed(() => {
  const xs = dev.series['odom_x_mm']?.v ?? []
  const ys = dev.series['odom_y_mm']?.v ?? []
  const n = Math.min(xs.length, ys.length)
  if (n < 2) return { points: '', cur: null as null | { x: number; y: number }, span: 0 }
  const start = Math.max(0, n - 800)
  const px: number[] = []
  const py: number[] = []
  for (let i = start; i < n; i++) { px.push(xs[i]); py.push(ys[i]) }
  const minX = Math.min(...px), maxX = Math.max(...px)
  const minY = Math.min(...py), maxY = Math.max(...py)
  const span = Math.max(maxX - minX, maxY - minY, 10)
  const sx = (v: number) => 10 + ((v - minX) / span) * 300
  const sy = (v: number) => 210 - ((v - minY) / span) * 200
  const points = px.map((x, i) => `${sx(x).toFixed(1)},${sy(py[i]).toFixed(1)}`).join(' ')
  const last = { x: sx(px[px.length - 1]), y: sy(py[py.length - 1]) }
  return { points, cur: last, span }
})

const modeName = (mode: number) => (mode === 0 ? '停止' : mode === 1 ? '前后' : mode === 2 ? '原地转' : '横移')

function clearSteps() {
  steps.value = []
}

/**
 * Hard-disabled in this build, including direct/programmatic invocation. Physical stop is
 * unverified; protocol reports and operator approval cannot unlock replay. Keep no executable
 * sequence, confirmation, timers or motion calls here, and no runtime override to re-enable it.
 */
function playSteps() {
  dev.toast('info', '运动回放已禁用', RECORDED_REPLAY_DISABLED_REASON)
}

/* ── lift manual control (0x32: mode 2 = position mm, mode 0 = stop) ───────────────────── */

/**
 * The lift axis is `motor_id = 4` on the wire (`MOTOR_ID_LIFT`), shown to the operator as **5**.
 * Only `mode 0` and `mode 2` exist on it (`1/3` answer `2 Unsupported`), so the panel offers
 * exactly those two: a target height and a stop. Everything else (range, whether position mode
 * is declared at all) comes from the profile — no model name is hard-coded here.
 */
const liftMotor = computed(() => motors.value.find((m) => m.kind === 'lift') ?? null)
const liftPosRange = computed(() => liftMotor.value?.limits.positionMm ?? null)
const liftMode2 = computed(() => liftMotor.value?.modes.includes(2) ?? false)
const liftSupported = computed(() => dev.capsAllow(0x32))

const lift = reactive({ target: 100, speed: 5, timeoutMs: 4000 })
/** Speed mode envelope (`0x32 mode = 1`, mm/s). */
const liftSpeedRange = computed(() => liftMotor.value?.limits.speedMmps ?? null)
/** Speed mode needs `mode = 1` declared — it is, once the firmware implements it. */
const liftMode1 = computed(() => liftMotor.value?.modes.includes(1) ?? false)
const liftCanRun = computed(() => !liftLock.value && liftMode1.value)
const liftSpeedOk = computed(() => {
  const r = liftSpeedRange.value
  const v = lift.speed
  return !!r && Number.isFinite(v) && v >= r.min && v <= r.max && v !== 0
})
const liftPending = ref(false)
const liftLock = computed(() => !liftSupported.value || !dev.connected || liftPending.value)
/** Sending a height needs a declared position mode *and* the capability bit. */
const liftCanMove = computed(() => !liftLock.value && liftMode2.value)
const liftStopLock = computed(() => !liftSupported.value || !dev.connected || !liftMotor.value)
const liftTargetOk = computed(() => {
  const r = liftPosRange.value
  const t = lift.target
  return !!r && Number.isFinite(t) && t >= r.min && t <= r.max
})
/** Position read-back comes from the profile's `0x12` channel (`lift_pos_mm` / `lift_tgt_mm`). */
const liftPos = computed(() => lastOf('lift_pos_mm'))
const liftTgt = computed(() => lastOf('lift_tgt_mm'))
const liftFeedbackLive = computed(() => !!dev.series['lift_pos_mm']?.v.length)

async function liftMove() {
  const motor = liftMotor.value
  if (!motor || !liftCanMove.value || !liftTargetOk.value) return
  liftPending.value = true
  try {
    await dev.motorCtrl({ motorId: motor.id, mode: 2, target: lift.target, timeoutMs: lift.timeoutMs })
  } finally {
    liftPending.value = false
  }
}

/**
 * Run at a target **speed** (`0x32 mode = 1`, mm/s, signed) until stopped or the timeout ends.
 * The device reports that motor on `0x11` from now on, so `target`/`measured` become live —
 * this is the manual hook used to watch the loop close on the chart.
 */
async function liftRunAtSpeed() {
  const motor = liftMotor.value
  if (!motor || !liftCanRun.value || !liftSpeedOk.value) return
  liftPending.value = true
  try {
    await dev.motorCtrl({ motorId: motor.id, mode: 1, target: lift.speed, timeoutMs: lift.timeoutMs })
  } finally {
    liftPending.value = false
  }
}

/** `LIFT_ZERO` (u8): write 1 to take the current position as the coordinate origin. */
const liftZeroSupported = computed(() => dev.params.some((p) => p.id === 'LIFT_ZERO'))

/** `ESTOP_RESET` (u8): clear the latched estop/fault. Motion is refused (4 State) until then. */
const estopResetSupported = computed(() => dev.params.some((p) => p.id === 'ESTOP_RESET'))
const estopResetting = ref(false)

async function clearEstopLatch() {
  estopResetting.value = true
  try {
    const out = await dev.writeParam('ESTOP_RESET', 1, () => workbenchActive)
    if (!out || out.result !== 'applied') return
    const latch = await dev.readParam('ESTOP_RESET', true)
    // ACK alone is not evidence that the latch cleared; never hide the warning on rejection.
    if (latch === 0 && dev.state !== 'fault') dev.dismissEstop()
  } finally {
    estopResetting.value = false
  }
}

async function liftSetZero() {
  if (liftLock.value) return
  liftPending.value = true
  try {
    const out = await dev.writeParam('LIFT_ZERO', 1, () => workbenchActive)
    // A neutral pulse value is not a physical calibration-completion report.
    if (out?.result === 'applied') await dev.readParam('LIFT_ZERO', true)
  } finally {
    liftPending.value = false
  }
}

async function liftStop() {
  const motor = liftMotor.value
  if (!motor || liftStopLock.value) return
  liftPending.value = true
  try {
    await dev.motorCtrl({ motorId: motor.id, mode: 0, target: 0, timeoutMs: 0 })
  } finally {
    liftPending.value = false
  }
}

/** Action buttons blur after click so a stray Space never re-fires them. */
function blurEv(ev: MouseEvent) {
  ;(ev.currentTarget as HTMLElement | null)?.blur()
}
function onChassis(mode: number, ev: MouseEvent) {
  void chassisMove(mode)
  blurEv(ev)
}
function onReportRate(ev: MouseEvent) {
  void dev.setRate(rateHz.value)
  ;(ev.currentTarget as HTMLElement | null)?.blur()
}

const noGyro = computed(() => dev.v13Ready && !dev.capsHas(CAP_IMU_GYRO))

/* ── report rate (existing CMD_REPORT_RATE path) ──────────────────────────────────────── */

const rateHz = ref(dev.reportHz || 20)
watch(
  () => dev.reportHz,
  (hz) => {
    if (hz) rateHz.value = hz
  },
)

/* ── UID profile cross-machine: shared only, per-unit calib skipped ───────────────────── */

const sharedSel = reactive<Record<string, boolean>>({})
const calibSel = reactive<Record<string, boolean>>({})
watch(
  () => profile.value?.params,
  (p) => {
    for (const id of p?.shared ?? []) if (sharedSel[id] === undefined) sharedSel[id] = true
    for (const id of p?.perUnitCalib ?? []) if (calibSel[id] === undefined) calibSel[id] = false
  },
  { immediate: true, deep: true },
)

const sharedIds = computed(() => profile.value?.params?.shared ?? [])
const calibIds = computed(() => profile.value?.params?.perUnitCalib ?? [])
const profileBusy = ref(false)

async function applyShared() {
  const ids = sharedIds.value.filter((id) => sharedSel[id] !== false)
  const values: Record<string, number> = {}
  for (const id of ids) {
    const v = dev.values[id]
    if (v != null) values[id] = v
  }
  if (!Object.keys(values).length) {
    dev.toast('info', '没有可下发的共享参数', '请先「读取全部参数」或改选其它项')
    return
  }
  profileBusy.value = true
  try {
    await dev.writeGroup('profile-shared', values)
  } finally {
    profileBusy.value = false
  }
}

/* ── AutoTuner (profile.autotune) ─────────────────────────────────────────────────────── */

const autotune = computed(() => profile.value?.autotune ?? null)
const autotuneEnabled = computed(() => !!autotune.value?.enabled)
const actuator = computed(() => autotune.value?.actuator ?? 'chassis')

function actuatorName(a: string): string {
  if (a === 'chassis') return '底盘'
  if (a === 'lift') return '升降'
  return a
}

/** Safety confirmation wording is chosen by actuator type (contract rule 8). */
function confirmLines(a: string): { label: string; value: string }[] {
  if (a === 'lift') {
    return [
      {
        label: '升降整定前置',
        // 上电位置即零点（固件 LIFT_ZERO_AT_POWERUP=1），且设备回零状态位在该配置下恒为
        // DONE —— 所以这一条只能由操作员担保：必须在上电后真正跑过一次回零（起跑或自检层），
        // 否则"行程中部"是相对上电位置而言的，整定的绝对高度没有意义。
        // 该配置下固件在任何路径都不回零（App_BeginHoming 被编译掉），所以"已回零"根本不是
        // 操作员能完成的事 —— 唯一可执行的等价条件是"上电前平台在机械最低位"。
        value: '上电前已把平台放到机械最低位置（本固件不回零），且现在位于行程中部',
      },
      { label: '空间检查', value: '上下无障碍物（软限位保护生效）' },
      { label: '坐标语义', value: '升降位置是相对上电零点的行程，不是机械绝对高度' },
    ]
  }
  return [{ label: '底盘整定前置', value: '车轮离地（整车悬空）' }]
}

// TunePhase is snake_case: precheck/stepping/fitting/applying/verifying are all "in flight".
const autotuneRunning = computed(() =>
  ['starting', 'precheck', 'stepping', 'fitting', 'applying', 'verifying', 'running', 'tuning'].includes(dev.autotune.phase),
)
const autotuneDone = computed(() => dev.autotune.phase === 'done')

async function startAutotune() {
  const a = actuator.value
  const confirm = a === 'lift' ? { homed: true, startMidTravel: true } : { wheelsOffGround: true }
  const ok = await dev.askConfirm({
    title: `启动自整定 · ${actuatorName(a)}`,
    lines: [...confirmLines(a), { label: '风控', value: '超调超过阈值或反馈中断将立即急停并回滚本轮参数' }],
    okText: '确认安全，开始整定',
    danger: true,
  })
  if (!ok) return
  await dev.autotuneStart({ actuator: a, motorId: autotune.value?.motorId ?? 0, confirm })
}

const saveToFlash = ref(false)
async function commitAutotune() {
  const ok = await dev.askConfirm({
    title: saveToFlash.value ? '应用并保存到 Flash' : '应用整定结果（仅 RAM）',
    lines: saveToFlash.value
      ? [{ label: '范围', value: '写入设备 RAM 并执行 CMD_SAVE 持久化到 Flash' }]
      : [{ label: '范围', value: '仅写入设备 RAM，掉电丢失' }],
    okText: saveToFlash.value ? '保存到 Flash' : '仅写 RAM',
    danger: false,
  })
  if (!ok) return
  await dev.autotuneCommit(saveToFlash.value)
}

onMounted(() => {
  if (!dev.profile && dev.connected) void dev.loadProfile()
})
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>工作台</h1>
        <p>按 <code>hello.profile</code> 与 <code>telemetry_meta</code> 动态生成：标签、单位、通道、执行器与安全前置条件全部来自设备协商，接入新机型不需改代码。</p>
      </div>
      <button class="btn" :disabled="!dev.connected" @click="dev.loadProfile(); blurEv($event)">刷新 Profile</button>
    </header>

    <div v-if="dev.capsFallback" class="banner warn">
      当前为 v1.2 兼容模式（HELLO 尾部缺失/异常）：动作工作台不可用。急停按钮保持可见但置灰。
    </div>

    <!-- Profile -->
    <section class="panel">
      <header class="ph">
        <h3>Profile</h3>
        <span class="mini">profileVersion {{ profile?.profileVersion ?? '—' }} · protoVer v{{ profile?.protoVer ?? dev.status?.hello?.protoVer ?? '—' }}</span>
      </header>
      <div class="body">
        <dl class="kv">
          <dt>显示名</dt><dd>{{ profile?.displayName || '—' }}</dd>
          <dt>机型</dt><dd class="mono">{{ profile?.deviceModel || dev.deviceModel || '—' }}</dd>
          <dt>业务类型</dt><dd>{{ profile?.businessTypes?.join('、') || '—' }}</dd>
          <dt>动作超时</dt><dd class="mono">{{ profile?.actionTimeoutMs ?? '—' }} ms</dd>
          <dt>运动阈值</dt><dd class="mono">{{ profile?.telemMotionThreshold ?? '—' }}</dd>
        </dl>
        <div class="caps">
          <span class="mini">能力位 caps = 0x{{ (dev.caps >>> 0).toString(16).padStart(8, '0') }}</span>
          <span v-for="c in capsChips" :key="c" class="capchip">{{ c }}</span>
          <span v-if="!capsChips.length" class="mini">无（v1.2 兼容）</span>
        </div>
      </div>
    </section>

    <!-- Telemetry channels -->
    <section class="panel">
      <header class="ph">
        <h3>遥测通道</h3>
        <span class="mini">字段顺序即线上 f32 顺序（不得重排）</span>
      </header>
      <div class="body">
        <div v-if="channels.length" class="chgrid">
          <article v-for="c in channels" :key="c.ch" class="chan" :class="{ on: subscribed.includes(c.ch) }">
            <header class="ch-h">
              <b>ch 0x{{ c.ch.toString(16).padStart(2, '0') }}</b>
              <span>{{ c.label }}</span>
              <button class="mini-btn" :disabled="channelBusy" @click.stop="toggleChannel(c.ch); blurEv($event)">
                {{ subscribed.includes(c.ch) ? '已订阅' : '订阅' }}
              </button>
            </header>
            <ul class="fields">
              <li v-for="f in c.fields" :key="f.key">
                <span class="mono">{{ f.key }}</span>
                <span class="fn">{{ f.label }}<em v-if="f.kind"> · {{ f.kind }}</em></span>
                <span class="fu">{{ f.displayUnit || f.unit }}</span>
              </li>
            </ul>
          </article>
        </div>
        <p v-else class="empty">设备尚未上报 telemetry_meta，且 Profile 未定义遥测通道。</p>
      </div>
    </section>

    <!-- Single-motor closed loop -->
    <section class="panel">
      <header class="ph">
        <h3>单电机闭环</h3>
        <div v-if="motors.length > 1" class="motor-pick">
          <button v-for="(m, i) in motors" :key="m.id" class="chip" :class="{ on: i === activeMotorIdx }" @click="activeMotorIdx = i">
            {{ m.name || `电机 ${uiMotorNum(m.id)}` }}
          </button>
        </div>
        <span v-else-if="activeMotor" class="mini">{{ activeMotor.name }} · {{ activeMotor.kind }} · {{ activeMotor.unit }}</span>
      </header>
      <div class="body">
        <template v-if="loopIds.length">
          <div class="readouts">
            <div class="ro"><span class="k">目标 ({{ loopSp?.label }})</span><strong class="mono">{{ lastOf(loopSp?.key ?? null) }}</strong></div>
            <div class="ro"><span class="k">实际 ({{ loopMe?.label }})</span><strong class="mono">{{ lastOf(loopMe?.key ?? null) }}</strong></div>
            <div class="ro"><span class="k">误差（前端计算）</span><strong class="mono err">{{ lastOf(loopMe?.key ? `${loopMe.key}.err` : null) }}</strong></div>
          </div>
          <LiveChart :ids="loopIds" :max="3" :height="260" title="闭环波形（误差 = setpoint − measured，由前端计算）" />
        </template>
        <p v-else class="empty">Profile / telemetry_meta 未给出 setpoint + measured 字段对，无法绘制闭环误差。</p>
      </div>
    </section>

    <!-- Chassis -->
    <section class="panel">
      <header class="ph">
        <h3>整车</h3>
        <span class="mini">底盘类型 {{ chassisKind }} · 距离显示单位 {{ distUnit }} · 按钮互斥且未应答前置灰</span>
      </header>
      <div class="body">
        <p v-if="noGyro" class="notice">无陀螺仪（未协商到 CAP_IMU_GYRO）：航向为编码器推算，转向随时间累积误差。</p>
        <p v-if="!chassisSupported" class="notice">未协商到底盘能力位（CAP_CHASSIS_DIFF / CAP_CHASSIS_MECANUM），底盘按钮不可用。</p>
        <p v-if="estopResetSupported" class="notice">
          急停（<code>0x02/0x08</code>）与故障锁存（<code>0x10–0x12</code>）期间，运动指令会回
          <code>4 (State)</code>；排除故障后显式「复位急停」。通信保护（<code>0x07</code>）与动作软超时（<code>0x09</code>）不锁存，
          不需要复位，但这些上报不证明物理停车，也不会自动恢复运动。State / Busy 也可能是反馈未就绪或参数提交恢复，须等待并人工确认。
          <button class="btn" :disabled="estopResetting" @click="clearEstopLatch(); blurEv($event)">
            {{ estopResetting ? '复位中…' : '复位急停' }}
          </button>
        </p>
        <div class="chassis-form">
          <label>直行距离 <input class="num" type="number" step="10" v-model.number="chassis.distance" /> {{ distUnit }}</label>
          <label>直行速度 <input class="num" type="number" step="10" v-model.number="chassis.lineSpeed" /> mm/s<template v-if="maxSpeed">（≤ {{ maxSpeed }}）</template></label>
          <label>转向角度 <input class="num" type="number" step="15" v-model.number="chassis.angle" /> deg<template v-if="maxTurnDeg">（≤ {{ maxTurnDeg }}）</template></label>
          <label>转向速度 <input class="num" type="number" step="5" v-model.number="chassis.turnSpeed" /> deg/s<template v-if="rotateSpeed">（≤ {{ rotateSpeed.max }}）</template></label>
          <label>超时 <input class="num" type="number" min="0" step="100" v-model.number="chassis.timeoutMs" /> ms<template v-if="chassis.timeoutMs < 1">（0 = 固件按距离 / 速度自动估时；仍可能上报软超时，但不证明物理停车；保护与看门狗不关闭）</template></label>
        </div>
        <div class="chassis-btns">
          <button class="btn danger" :disabled="!chassisSupported || !dev.connected" @click="onChassis(0, $event)">停止</button>
          <button class="btn" :disabled="chassisLock || !chassisModeEnabled(1)" @click="onChassis(1, $event)">前后 {{ chassis.distance }}{{ distUnit }}</button>
          <button class="btn" :disabled="chassisLock || !chassisModeEnabled(2)" @click="onChassis(2, $event)">原地转 {{ chassis.angle }}°</button>
          <button class="btn" :disabled="chassisLock || !chassisModeEnabled(3)" @click="onChassis(3, $event)">横移</button>
          <span v-if="chassisPending" class="mini">发送中，等待应答…</span>
        </div>
        <p class="mini">
          线上 `0x34` 的 value/speed 量纲随 mode 变：mode 1（前后）/ 3（横移）是 {{ distUnit }}/mm/s，
          <strong>mode 2（原地转）是 deg / deg/s</strong>，故两者分开填写；显示单位 {{ distUnit }} 由 Profile 的
          displayUnit 决定，下发前自动换算回 mm。转向速度未在 Profile 声明时该按钮保持置灰。
        </p>
      </div>
    </section>

    <!-- Motion record / replay (0x34 + 0x10 odometry) -->
    <section class="panel">
      <header class="ph">
        <h3>运动录制 / 回放</h3>
        <span class="mini">保留录制；本构建禁用自动回放，协议终态不能证明物理停车</span>
      </header>
      <div class="body">
        <p class="banner warn" role="alert">{{ RECORDED_REPLAY_DISABLED_REASON }}</p>
        <div class="chassis-btns">
          <label class="chk"><input type="checkbox" v-model="recording" :disabled="steps.length >= MAX_MOTION_STEPS" /> 录制</label>
          <button class="btn primary" disabled :title="RECORDED_REPLAY_DISABLED_REASON" @click="playSteps(); blurEv($event)">
            回放已禁用（{{ steps.length }} 步）
          </button>
          <button class="btn" :disabled="!steps.length" @click="clearSteps(); blurEv($event)">清空</button>
          <span class="mini">
            里程计 x {{ odom.x != null ? odom.x.toFixed(1) : '—' }} ·
            y {{ odom.y != null ? odom.y.toFixed(1) : '—' }} ·
            yaw {{ odom.yaw != null ? odom.yaw.toFixed(1) : '—' }}
          </span>
        </div>
        <ol v-if="steps.length" class="steps">
          <li v-for="(s, i) in steps" :key="i">
            <span class="mono">{{ i + 1 }}.</span>
            {{ modeName(s.mode) }}
            <span class="mono">{{ s.value.toFixed(0) }}{{ s.mode === 2 ? '°' : 'mm' }}</span>
            @ <span class="mono">{{ s.speed }}</span> {{ s.mode === 2 ? 'deg/s' : 'mm/s' }}
            <button class="mini-btn" @click="steps.splice(i, 1)">✕</button>
          </li>
        </ol>
        <p v-else class="mini">还没有录制。勾上「录制」，再到「整车」里点一次动作就会记一步。</p>
        <svg v-if="trace.points" viewBox="0 0 320 220" class="trace">
          <polyline :points="trace.points" fill="none" stroke="currentColor" stroke-width="1.5" />
          <circle v-if="trace.cur" :cx="trace.cur.x" :cy="trace.cur.y" r="3" fill="currentColor" />
        </svg>
        <p v-else class="mini">还没有里程计轨迹（需订阅 0x10 通道）。</p>
      </div>
    </section>

    <!-- Lift manual control (0x32) -->
    <section class="panel">
      <header class="ph">
        <h3>升降手控</h3>
        <span class="mini">
          0x32 · 位置(mode 2, mm) / 停(mode 0) · 操作号
          {{ liftMotor ? uiMotorNum(liftMotor.id) : '—' }}<template v-if="liftMotor">（线缆 motor_id {{ liftMotor.id }}）</template>
        </span>
      </header>
      <div class="body">
        <p class="notice">
          <strong>上电前必须把丝杆放到机械最低位置。</strong>
          本固件上电位置即零点（LIFT_ZERO_AT_POWERUP=1），任何路径都不会回零 ——
          下面的位置是<strong>相对上电零点的行程</strong>，不是机械绝对高度。
        </p>
        <p v-if="!liftSupported" class="notice">未协商到 CAP_MOTOR_CTRL，升降手控不可用。</p>
        <p v-else-if="!liftMotor" class="notice">Profile 未声明升降轴（kind = lift），手控不可用。</p>
        <p v-else-if="!liftMode2" class="notice">该机型未声明升降位置模式（mode 2），只能停止。</p>

        <div class="readouts">
          <div class="ro"><span class="k">当前位置 (mm)</span><strong class="mono">{{ liftPos }}</strong></div>
          <div class="ro"><span class="k">目标位置 (mm)</span><strong class="mono">{{ liftTgt }}</strong></div>
        </div>
        <p v-if="liftMotor && !liftFeedbackLive" class="mini">
          未收到 0x12 遥测：到「遥测通道」勾选它之后才有位置回显（不影响下发）。
        </p>

        <div class="chassis-form">
          <label>
            目标高度
            <input
              class="num" type="number" step="5"
              :min="liftPosRange?.min ?? 0" :max="liftPosRange?.max ?? 0"
              v-model.number="lift.target"
            /> mm<template v-if="liftPosRange">（{{ liftPosRange.min }}–{{ liftPosRange.max }}）</template>
          </label>
          <label v-if="liftMode1">
            目标速度
            <input class="num" type="number" step="0.5" :min="liftSpeedRange?.min ?? 0" :max="liftSpeedRange?.max ?? 0"
                   v-model.number="lift.speed" /> mm/s<template v-if="liftSpeedRange">（{{ liftSpeedRange.min }}–{{ liftSpeedRange.max }}）</template>
          </label>
          <label>超时 <input class="num" type="number" min="0" step="500" v-model.number="lift.timeoutMs" /> ms</label>
        </div>
        <div class="chassis-btns">
          <button class="btn primary" :disabled="!liftCanMove || !liftTargetOk" @click="liftMove(); blurEv($event)">
            移动到 {{ lift.target }} mm
          </button>
          <button v-if="liftMode1" class="btn" :disabled="!liftCanRun || !liftSpeedOk" @click="liftRunAtSpeed(); blurEv($event)">
            以 {{ lift.speed }} mm/s 运行
          </button>
          <button v-if="liftZeroSupported" class="btn" :disabled="liftLock" @click="liftSetZero(); blurEv($event)">
            设当前为零点
          </button>
          <button class="btn danger" :disabled="liftStopLock" @click="liftStop(); blurEv($event)">停止</button>
          <span v-if="liftPending" class="mini">发送中，等待应答…</span>
        </div>
        <p v-if="liftZeroSupported" class="mini">
          对零流程：先把平台放到机械最低 → 点「设当前为零点」（写 <code>LIFT_ZERO=1</code>，只重设坐标原点、不驱动电机）→ 之后所有高度都相对这个点。
        </p>
        <p class="mini">
          升降只接受 停(0) / 位置(2)：mode 1/3 固件回 <code>2 Unsupported</code>，故面板不提供。
          超时填 0 = 固件自动估算（不是"不限时"）。位置超出区间时上位机会钳位；固件对 &gt; 行程上限
          的位置不只会拒绝，还会置位故障标志，所以这里按 Profile 上限约束输入。
        </p>
      </div>
    </section>

    <!-- Report rate -->
    <section class="panel">
      <header class="ph"><h3>上报频率</h3><span class="mini">复用既有 CMD_REPORT_RATE 请求</span></header>
      <div class="body row">
        <label>频率 <input class="num" type="number" min="1" max="100" step="1" v-model.number="rateHz" /> Hz</label>
        <button class="btn" :disabled="!dev.connected" @click="onReportRate($event)">应用</button>
        <span class="mini">当前 {{ dev.reportHz || '—' }} Hz</span>
      </div>
    </section>

    <!-- UID profile cross-machine -->
    <section class="panel">
      <header class="ph"><h3>UID 档案跨机下发</h3><span class="mini">默认只勾选 params.shared；perUnitCalib 本车标定默认跳过</span></header>
      <div class="body">
        <div class="cols">
          <div class="col">
            <h4>共享调参（shared）</h4>
            <label v-for="id in sharedIds" :key="id" class="chk">
              <input type="checkbox" v-model="sharedSel[id]" /> <span class="mono">{{ id }}</span>
            </label>
            <p v-if="!sharedIds.length" class="mini">Profile 未列 shared 参数。</p>
          </div>
          <div class="col">
            <h4>本车标定（perUnitCalib）· 默认跳过</h4>
            <label v-for="id in calibIds" :key="id" class="chk muted">
              <input type="checkbox" v-model="calibSel[id]" /> <span class="mono">{{ id }}</span>
            </label>
            <p v-if="!calibIds.length" class="mini">Profile 未列 perUnitCalib 参数。</p>
          </div>
        </div>
        <footer class="ffoot">
          <button class="btn primary" :disabled="!dev.connected || profileBusy || !sharedIds.length" @click="applyShared(); blurEv($event)">
            {{ profileBusy ? '下发中…' : '仅下发共享调参' }}
          </button>
          <span class="mini">本车标定项不会随档案下发，避免把另一台车的机械零偏带过来。</span>
        </footer>
      </div>
    </section>

    <!-- AutoTuner -->
    <section class="panel">
      <header class="ph"><h3>自整定 AutoTuner</h3><span class="mini">{{ autotuneEnabled ? '状态机 1 Hz 轮询' : 'Profile 未启用' }}</span></header>
      <div class="body">
        <template v-if="autotuneEnabled">
          <div class="at-controls">
            <span class="ro-inline">执行器 <b>{{ actuatorName(actuator) }}</b></span>
            <span class="ro-inline">
              电机 <b class="mono">{{ autotune ? uiMotorNum(autotune.motorId) : '—' }}</b>
              <template v-if="autotune">（线缆 motor_id {{ autotune.motorId }}）</template>
            </span>
            <button class="btn primary" :disabled="autotuneRunning" @click="startAutotune(); blurEv($event)">开始整定</button>
            <button class="btn danger" :disabled="!autotuneRunning" @click="dev.autotuneCancel(); blurEv($event)">取消（回滚本轮）</button>
          </div>

          <div class="at-progress">
            <div class="ro"><span class="k">相位</span><strong>{{ dev.autotune.phase }}</strong></div>
            <div class="ro"><span class="k">轮次</span><strong class="mono">{{ dev.autotune.round }}/{{ dev.autotune.maxRounds || autotune?.maxRounds || '—' }}</strong></div>
            <div class="ro"><span class="k">超调</span><strong class="mono">{{ dev.autotune.lastOvershootPct ?? '—' }}%</strong></div>
            <div class="ro">
              <span class="k">拟合</span>
              <strong class="mono">{{ dev.autotune.fitted ? `Kp ${dev.autotune.fitted.kp} Ki ${dev.autotune.fitted.ki} Kd ${dev.autotune.fitted.kd}` : '—' }}</strong>
            </div>
          </div>

          <div class="at-commit" v-if="autotuneDone">
            <label class="chk"><input type="checkbox" v-model="saveToFlash" /> 保存至 Flash（不勾选则只写 RAM）</label>
            <button class="btn primary" @click="commitAutotune(); blurEv($event)">应用整定结果</button>
          </div>

          <p class="mini">
            安全前置：{{ confirmLines(actuator).map((l) => `${l.label}：${l.value}`).join('；') }}。
            任一超调超过阈值（{{ autotune?.maxOvershootPct ?? 50 }}%）或反馈中断将立即急停并回滚。
            循环参数：速度环 {{ autotune?.speedLoop?.kp || '—' }} / 位置环 {{ autotune?.positionLoop?.kp || '—' }}。
          </p>
        </template>
        <p v-else class="empty">Profile 的 <code>autotune.enabled</code> 为 false，或当前机型不支持自整定。</p>
      </div>
    </section>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.page-h { display: flex; justify-content: space-between; align-items: flex-start; gap: 16px; }
.page-h h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; max-width: 820px; font-size: 12.5px; color: var(--tx3); line-height: 1.6; }
.page-h code, .body code { font-family: var(--mono); font-size: 11.5px; }
.banner { padding: 10px 14px; border-radius: var(--radius); font-size: 12.5px; border: 1px solid var(--bd); }
.banner.warn { background: color-mix(in srgb, var(--warn) 14%, transparent); color: var(--warn-tx); border-color: color-mix(in srgb, var(--warn) 40%, var(--bd)); }
.panel { border: 1px solid var(--bd); border-radius: var(--radius); background: var(--panel); box-shadow: var(--sh); overflow: hidden; }
.ph { display: flex; justify-content: space-between; align-items: center; gap: 10px; padding: 11px 14px; background: var(--panel2); border-bottom: 1px solid var(--bd); flex-wrap: wrap; }
.ph h3 { margin: 0; font-size: 13px; font-weight: 650; }
.mini { font-size: 11px; color: var(--tx3); }
.body { padding: 14px; display: flex; flex-direction: column; gap: 12px; }
.body.row { flex-direction: row; align-items: center; gap: 14px; flex-wrap: wrap; }
.kv { display: grid; grid-template-columns: 90px 1fr; gap: 6px 12px; margin: 0; }
.kv dt { color: var(--tx3); font-size: 12px; }
.kv dd { margin: 0; color: var(--tx); font-size: 13px; }
.mono { font-family: var(--mono); font-variant-numeric: tabular-nums; }
.caps { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.capchip { font-size: 11px; padding: 3px 9px; border-radius: 999px; background: var(--ac-tint); color: var(--ac-tx); border: 1px solid var(--ac); }
.chip { font-size: 11px; padding: 3px 9px; border-radius: 999px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); cursor: pointer; }
.chip.on { background: var(--ac-tint); color: var(--ac-tx); border-color: var(--ac); }
.chgrid { display: grid; grid-template-columns: repeat(auto-fill, minmax(250px, 1fr)); gap: 12px; }
.chan { border: 1px solid var(--bd); border-radius: 10px; background: var(--panel2); padding: 10px 12px; display: flex; flex-direction: column; gap: 8px; cursor: pointer; }
.chan.on { border-color: var(--ac); }
.ch-h { display: flex; align-items: center; gap: 8px; font-size: 12px; color: var(--tx2); }
.ch-h b { font-family: var(--mono); color: var(--tx); }
.mini-btn { margin-left: auto; font-size: 11px; padding: 2px 8px; border-radius: 6px; border: 1px solid var(--bd2); background: var(--panel); color: var(--ac-tx); cursor: pointer; }
.fields { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 4px; }
.fields li { display: grid; grid-template-columns: 1fr 1.6fr auto; gap: 6px; font-size: 11.5px; color: var(--tx3); }
.fn { color: var(--tx2); }
.fn em { font-style: normal; color: var(--tx3); }
.fu { color: var(--tx3); }
.motor-pick { display: flex; gap: 6px; }
.readouts, .at-progress { display: flex; gap: 12px; flex-wrap: wrap; }
.ro { display: flex; flex-direction: column; gap: 2px; padding: 8px 12px; border: 1px solid var(--bd); border-radius: 9px; background: var(--panel2); min-width: 92px; }
.ro .k { font-size: 11px; color: var(--tx3); }
.ro strong { font-size: 16px; color: var(--tx); }
.ro strong.err { color: var(--err-tx); }
.notice { margin: 0; padding: 8px 12px; border-radius: 9px; background: color-mix(in srgb, var(--warn) 12%, transparent); color: var(--warn-tx); font-size: 12px; }
.chassis-form { display: flex; gap: 14px; flex-wrap: wrap; }
.chassis-form label, .row label, .at-controls { display: inline-flex; align-items: center; gap: 6px; font-size: 12px; color: var(--tx2); }
.chassis-btns { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
.steps { margin: 0; padding-left: 18px; display: flex; flex-direction: column; gap: 3px; font-size: 12px; }
.steps li.on { color: var(--acc, #2aa7b8); font-weight: 650; }
.mini-btn { border: 0; background: transparent; color: var(--tx3); cursor: pointer; font-size: 11px; }
.trace { width: 100%; max-width: 420px; height: auto; color: var(--acc, #2aa7b8); border: 1px solid var(--bd); border-radius: 9px; background: var(--panel2); }
.num { width: 96px; padding: 5px 8px; border: 1px solid var(--bd2); border-radius: 7px; background: var(--panel); color: var(--tx); font-family: var(--mono); }
.btn { padding: 6px 14px; border-radius: 8px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); cursor: pointer; font-size: 13px; }
.btn:hover:not(:disabled) { border-color: var(--ac); color: var(--ac-tx); }
.btn:disabled { opacity: .5; cursor: not-allowed; }
.btn.primary { background: var(--ac-tint); color: var(--ac-tx); border-color: var(--ac); }
.btn.danger { background: color-mix(in srgb, var(--err) 12%, transparent); color: var(--err-tx); border-color: color-mix(in srgb, var(--err) 40%, var(--bd)); }
.cols { display: grid; grid-template-columns: 1fr 1fr; gap: 16px; }
.col h4 { margin: 0 0 8px; font-size: 12px; color: var(--tx2); }
.chk { display: flex; align-items: center; gap: 7px; font-size: 12px; padding: 3px 0; }
.chk.muted { color: var(--tx3); }
.ffoot { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
.empty { margin: 0; font-size: 12.5px; color: var(--tx3); }
.ro-inline { font-size: 12px; color: var(--tx2); }
.ro-inline b { color: var(--tx); }
.at-controls, .at-commit { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
</style>
