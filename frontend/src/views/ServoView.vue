<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { useDevice } from '../stores/device'
import { uiServoNum } from '../utils/ids'
import { CAP_SERVO_CTRL } from '../types/protocol'
import type { ActionView, WriteOutcome } from '../types/protocol'

const dev = useDevice()

/** Fixed pdef slots; the pdef and firmware decide which ones actually exist. */
const MAX_SERVOS = 8
const COUNT_KEY = 'btdv_servo_count'
const QUICK = [0, 45, 90, 135, 180, 270]

function idOf(index: number) {
  return `SERVO${index}_ANGLE`
}

/** Cookies are host-scoped (port-independent), so the count survives a backend relaunch. */
function loadCount(): number {
  const raw = Number(
    document.cookie
      .split('; ')
      .find((c) => c.startsWith(`${COUNT_KEY}=`))
      ?.slice(COUNT_KEY.length + 1),
  )
  return Number.isInteger(raw) && raw >= 1 && raw <= MAX_SERVOS ? raw : 1
}

function saveCount(n: number) {
  document.cookie = `${COUNT_KEY}=${n}; path=/; max-age=31536000; SameSite=Lax`
}

const count = ref(loadCount())
const angles = ref<number[]>(Array.from({ length: MAX_SERVOS }, () => 90))
const reading = ref(false)
let initialized = false
let valuesSeen = false

function meta(index: number) {
  return dev.param(idOf(index))
}
function minOf(index: number) {
  return meta(index)?.min ?? 0
}
function maxOf(index: number) {
  return meta(index)?.max ?? 270
}
function stepOf(index: number) {
  return meta(index)?.step ?? 1
}
function supported(index: number) {
  return !!meta(index)
}

function initAngles(force = false) {
  if (initialized && !force) return
  for (let i = 1; i <= MAX_SERVOS; i++) {
    const v = dev.values[idOf(i)]
    angles.value[i - 1] = v ?? meta(i)?.default ?? 90
  }
  initialized = true
}

watch(
  () => dev.table,
  (t) => {
    if (t) initAngles()
  },
  { immediate: true },
)
watch(
  () => Object.keys(dev.values).length,
  (n) => {
    if (n && !valuesSeen) {
      valuesSeen = true
      initAngles(true)
    }
  },
)

onMounted(() => {
  initAngles()
})

function setCount(next: number) {
  const n = Math.min(MAX_SERVOS, Math.max(1, Math.round(next)))
  count.value = n
  saveCount(n)
  // Newly revealed slots inherit the device value (or the table default).
  for (let i = 1; i <= n; i++) {
    const v = dev.values[idOf(i)]
    if (v != null) angles.value[i - 1] = v
  }
}

function normalize(index: number) {
  const n = Number(angles.value[index - 1])
  const fallback = meta(index)?.default ?? 90
  angles.value[index - 1] = Number.isFinite(n)
    ? Math.min(maxOf(index), Math.max(minOf(index), n))
    : fallback
}

function setAngle(index: number, value: number) {
  angles.value[index - 1] = value
}

const visible = computed(() => Array.from({ length: count.value }, (_, i) => i + 1))

const invalid = computed(() =>
  visible.value.filter((i) => {
    const a = Number(angles.value[i - 1])
    return !Number.isFinite(a) || a < minOf(i) || a > maxOf(i)
  }),
)

const missing = computed(() => visible.value.filter((i) => !supported(i)))

const canSend = computed(() => dev.connected && invalid.value.length === 0 && missing.value.length === 0)

function outcomeOf(index: number): WriteOutcome | undefined {
  const id = idOf(index)
  return dev.lastServo?.servos.find((s) => s.paramId === id)
}

function outcomeText(o: WriteOutcome): string {
  if (o.result === 'applied' && o.readbackOk) {
    return `已生效 · 回读 ${o.readback ?? o.deviceValue ?? '—'}°`
  }
  switch (o.result) {
    case 'readback_mismatch':
      return `回读不一致（${o.readback ?? '—'}°）`
    case 'rejected':
      return `被拒绝${o.code != null ? ` · ${o.code}` : ''}`
    case 'timeout':
      return '超时未应答'
    case 'blocked':
      return '下发被拦截'
    default:
      return o.message || o.result
  }
}

function outcomeTone(o: WriteOutcome): string {
  return o.result === 'applied' && o.readbackOk ? 'ok' : 'bad'
}

async function send() {
  if (!canSend.value) return
  const items = visible.value.map((i) => ({ index: i, angle: Number(angles.value[i - 1]) }))
  await dev.sendServos(items)
}

async function readBack() {
  if (!dev.connected) return
  reading.value = true
  let failed = 0
  try {
    for (const i of visible.value) {
      if (!supported(i)) continue
      const v = await dev.readParam(idOf(i), true)
      if (v != null) angles.value[i - 1] = v
      else failed++
    }
  } finally {
    reading.value = false
  }
  if (failed) dev.toast('info', `${failed} 路未读到`, '设备可能未实现该槽（2004）')
}

const summary = computed(() => {
  const last = dev.lastServo
  if (!last) return '尚未下发'
  return `最近一次 ${last.applied}/${last.servos.length} 路生效 · ${last.elapsedMs} ms`
})

/* ── v1.3 `servo.ctrl` path ───────────────────────────────────────────────────────────────
 * Same page, second mode: gated on CAP_SERVO_CTRL + a negotiated v1.3 HELLO. When the
 * capability is missing (or the tail is malformed) the page falls back to `servo.set`
 * (`SERVOn_ANGLE`) above — never a second servo page (contract §4 rule 6). */
const ctrlMode = computed(() => dev.v13Ready && dev.capsHas(CAP_SERVO_CTRL))

interface CSlot {
  servoId: number
  label: string
  min: number
  max: number
  step: number
}

/** Slots come from `profile.servos`; synthesised from the pdef only when the profile is silent. */
const cslots = computed<CSlot[]>(() => {
  const prof = dev.profile?.servos ?? []
  if (prof.length) {
    return prof.map((s) => ({ servoId: s.id, label: s.name || `舵机 ${uiServoNum(s.id)}`, min: s.requestDeg.min, max: s.requestDeg.max, step: 1 }))
  }
  const out: CSlot[] = []
  for (let i = 1; i <= count.value; i++) {
    out.push({ servoId: i - 1, label: `舵机 ${i}`, min: minOf(i), max: maxOf(i), step: stepOf(i) })
  }
  return out
})

const ctrlAngles = reactive<Record<number, number>>({})
const ctrlResults = reactive<Record<number, ActionView | null>>({})
/** Transition time for `servo.ctrl`; 0 lets the firmware choose its default. */
const durationMs = ref(0)
const busyServos = reactive<Record<number, boolean>>({})
/** Latest-Wins throttle (30–50 ms): only the newest slider value is ever sent. */
const THROTTLE_MS = 40
const ctrlTimers = new Map<number, ReturnType<typeof setTimeout>>()

function clampSlot(slot: CSlot, v: number): number {
  if (!Number.isFinite(v)) return slot.min
  return Math.min(slot.max, Math.max(slot.min, v))
}

function initCtrlAngles() {
  for (const slot of cslots.value) {
    if (ctrlAngles[slot.servoId] == null) ctrlAngles[slot.servoId] = clampSlot(slot, slot.min + (slot.max - slot.min) / 2)
  }
}

watch(cslots, initCtrlAngles, { immediate: true })

async function commitCtrl(slot: CSlot) {
  busyServos[slot.servoId] = true
  try {
    const a = await dev.servoCtrl({ servoId: slot.servoId, angleDeg: ctrlAngles[slot.servoId], durationMs: durationMs.value })
    ctrlResults[slot.servoId] = a
    // The firmware-clamped angle wins: write it back to the slider.
    if (a?.clampedDeg != null) ctrlAngles[slot.servoId] = a.clampedDeg
  } finally {
    busyServos[slot.servoId] = false
  }
}

/** Slider drag: adopt the value locally and schedule the latest value to be sent. */
function onCtrlInput(slot: CSlot, value: number) {
  ctrlAngles[slot.servoId] = clampSlot(slot, value)
  const t = ctrlTimers.get(slot.servoId)
  if (t) clearTimeout(t)
  ctrlTimers.set(
    slot.servoId,
    setTimeout(() => {
      ctrlTimers.delete(slot.servoId)
      void commitCtrl(slot)
    }, THROTTLE_MS),
  )
}

/** Preset buttons jump straight to a value and send immediately (cancels any pending throttle). */
function ctrlPreset(slot: CSlot, value: number) {
  const t = ctrlTimers.get(slot.servoId)
  if (t) {
    clearTimeout(t)
    ctrlTimers.delete(slot.servoId)
  }
  ctrlAngles[slot.servoId] = clampSlot(slot, value)
  void commitCtrl(slot)
}

/** Action buttons blur after click so a stray Space never re-fires them. */
function presetClick(slot: CSlot, value: number, ev: MouseEvent) {
  ctrlPreset(slot, value)
  ;(ev.currentTarget as HTMLElement | null)?.blur()
}

function ctrlResultText(slot: CSlot): string {
  const a = ctrlResults[slot.servoId]
  if (!a) return ''
  if (a.unconfirmed) return '未确认，可能已执行'
  if (a.ok) return `已生效${a.clampedDeg != null ? ` · 钳位 ${a.clampedDeg}°` : ''}`
  return `被拒绝 · ${a.result}`
}

onBeforeUnmount(() => {
  for (const t of ctrlTimers.values()) clearTimeout(t)
  ctrlTimers.clear()
})
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>舵机</h1>
        <p>
          单一舵机页，按能力自动双模：协商到 <code>CAP_SERVO_CTRL</code> 且 v1.3 时走 <code>servo.ctrl</code>（安全钳位、
          Latest-Wins 节流）；否则回退 v1.2 的 <code>servo.set</code>（<code>SERVOn_ANGLE</code> 逐路下发并回读）。
        </p>
      </div>
      <div class="hright">
        <span class="mode" :class="{ ctrl: ctrlMode }">
          {{ ctrlMode ? 'servo.ctrl（v1.3）' : 'servo.set（v1.2 回退）' }}
        </span>
        <div v-if="!ctrlMode || !(dev.profile?.servos?.length)" class="count" role="group" aria-label="舵机数量">
          <button class="step" :disabled="count <= 1" aria-label="减少舵机" @click="setCount(count - 1)">−</button>
          <span class="cnum"><strong>{{ count }}</strong> 路</span>
          <button class="step" :disabled="count >= MAX_SERVOS" aria-label="增加舵机" @click="setCount(count + 1)">+</button>
        </div>
      </div>
    </header>

    <!-- v1.3 servo.ctrl mode -->
    <template v-if="ctrlMode">
      <div class="summary">
        <div class="card">
          <span class="k">当前模式</span>
          <strong>servo.ctrl</strong>
          <span class="s">0x33 · 安全钳位回写 · 非幂等不重发</span>
        </div>
        <div class="card">
          <span class="k">舵机数（Profile）</span>
          <strong>{{ cslots.length }} <small>路</small></strong>
          <span class="s">{{ dev.profile?.servos?.length ? '来自 hello.profile' : 'Profile 未列，按 pdef 合成' }}</span>
        </div>
        <div class="card">
          <span class="k">过渡时间</span>
          <strong>{{ durationMs }} <small>ms</small></strong>
          <span class="s">0 = 固件默认</span>
        </div>
      </div>

      <section class="panel">
        <header class="ph">
          <h3>角度设定（servo.ctrl）</h3>
          <div class="dur">
            <label class="mini" for="servo-dur">过渡时间 ms</label>
            <input id="servo-dur" class="num" type="number" min="0" max="10000" step="10" v-model.number="durationMs" />
          </div>
        </header>

        <div class="grid">
          <article v-for="slot in cslots" :key="slot.servoId" class="servo">
            <header class="sh">
              <b>{{ slot.label }}</b>
              <span class="mono">舵机 {{ uiServoNum(slot.servoId) }}（线缆 servo_id {{ slot.servoId }}）</span>
            </header>

            <div class="readout">
              <strong>{{ ctrlAngles[slot.servoId] ?? '—' }}<small>°</small></strong>
              <span v-if="busyServos[slot.servoId]" class="tag idle">发送中…</span>
              <span v-else-if="ctrlResults[slot.servoId]" class="tag" :class="ctrlResults[slot.servoId]!.unconfirmed ? 'bad' : ctrlResults[slot.servoId]!.ok ? 'ok' : 'bad'">
                {{ ctrlResultText(slot) }}
              </span>
            </div>

            <input
              class="range"
              type="range"
              :min="slot.min"
              :max="slot.max"
              :step="slot.step"
              :value="ctrlAngles[slot.servoId] ?? slot.min"
              :aria-label="`${slot.label} 角度`"
              @input="onCtrlInput(slot, Number(($event.target as HTMLInputElement).value))"
            />

            <div class="nrow">
              <input
                class="num"
                type="number"
                :min="slot.min"
                :max="slot.max"
                :step="slot.step"
                :value="ctrlAngles[slot.servoId]"
                @input="onCtrlInput(slot, Number(($event.target as HTMLInputElement).value))"
              />
              <span class="unit">°</span>
              <div class="quick">
                <button
                  v-for="q in QUICK.filter((v) => v >= slot.min && v <= slot.max)"
                  :key="q"
                  class="chip"
                  :class="{ on: ctrlAngles[slot.servoId] === q }"
                  @click="presetClick(slot, q, $event)"
                >
                  {{ q }}
                </button>
              </div>
            </div>
          </article>
        </div>

        <footer class="ffoot">
          <span class="hint">
            滑动按 {{ THROTTLE_MS }} ms Latest-Wins 节流，只发送最新值；返回值中的 <code>clampedDeg</code> 会回写滑块。
            非幂等命令超时只报「未确认，可能已执行」，不会自动重发。
          </span>
        </footer>
      </section>
    </template>

    <!-- v1.2 servo.set fallback -->
    <template v-else>
    <div class="summary">
      <div class="card">
        <span class="k">已配置</span>
        <strong>{{ count }} <small>路</small></strong>
        <span class="s">上限 {{ MAX_SERVOS }} 路</span>
      </div>
      <div class="card">
        <span class="k">参数表槽位</span>
        <strong>{{ visible.filter(supported).length }}/{{ count }}</strong>
        <span class="s">{{ missing.length ? `缺少 ${missing.map((i) => idOf(i)).join('、')}` : '齐全；设备未实现时返回 2004' }}</span>
      </div>
      <div class="card" :class="{ warnish: dev.lastServo?.failed }">
        <span class="k">最近一次</span>
        <strong>{{ dev.lastServo ? `${dev.lastServo.applied}/${dev.lastServo.servos.length}` : '—' }}</strong>
        <span class="s">{{ summary }}</span>
      </div>
    </div>

    <section class="panel">
      <header class="ph">
        <h3>角度设定</h3>
        <span class="mini">范围 {{ minOf(1) }}–{{ maxOf(1) }}° · 步进 {{ stepOf(1) }}° · 逐路回读校验</span>
      </header>

      <div class="grid">
        <article v-for="i in visible" :key="i" class="servo" :class="{ missing: !supported(i) }">
          <header class="sh">
            <b>舵机 {{ i }}</b>
            <span class="mono">{{ idOf(i) }}</span>
          </header>

          <div class="readout">
            <strong class="mono">{{ Number(angles[i - 1]).toFixed(0) }}<small>°</small></strong>
            <span v-if="!supported(i)" class="tag bad">参数表无此槽</span>
            <span v-else-if="outcomeOf(i)" class="tag" :class="outcomeTone(outcomeOf(i)!)">{{ outcomeText(outcomeOf(i)!) }}</span>
            <span v-else class="tag idle">未下发</span>
          </div>

          <input
            class="range"
            type="range"
            :min="minOf(i)"
            :max="maxOf(i)"
            :step="stepOf(i)"
            :value="angles[i - 1]"
            :disabled="!supported(i)"
            :aria-label="`舵机 ${i} 角度`"
            @input="setAngle(i, Number(($event.target as HTMLInputElement).value))"
          />

          <div class="nrow">
            <input
              class="num"
              type="number"
              :min="minOf(i)"
              :max="maxOf(i)"
              :step="stepOf(i)"
              :value="angles[i - 1]"
              :disabled="!supported(i)"
              :class="{ bad: invalid.includes(i) }"
              @input="setAngle(i, Number(($event.target as HTMLInputElement).value))"
              @change="normalize(i)"
            />
            <span class="unit">°</span>
            <div class="quick">
              <button
                v-for="q in QUICK"
                :key="q"
                class="chip"
                :class="{ on: Number(angles[i - 1]) === q }"
                :disabled="!supported(i) || q < minOf(i) || q > maxOf(i)"
                @click="setAngle(i, q)"
              >
                {{ q }}
              </button>
            </div>
          </div>
        </article>
      </div>

      <footer class="ffoot">
        <button class="btn primary" :disabled="!canSend" @click="send">确定并发送</button>
        <button class="btn" :disabled="!dev.connected || reading" @click="readBack">
          {{ reading ? '读取中…' : '读取当前角度' }}
        </button>
        <span class="hint">
          <template v-if="!dev.connected">先在「设置 → 链路」连接设备。</template>
          <template v-else-if="missing.length">参数表缺少 {{ missing.map((i) => idOf(i)).join('、') }}，请更新 pdef 后重新封存。</template>
          <template v-else-if="invalid.length">有 {{ invalid.length }} 路角度越界，修正后才能发送。</template>
          <template v-else>发送按 1→{{ count }} 顺序逐路进行，某一路失败不会中断其余路。</template>
        </span>
      </footer>
    </section>

    <p class="note">
      固件需在 btdbg 参数表中实现 <code>SERVO1_ANGLE</code>…<code>SERVO8_ANGLE</code>；未实现的槽位会返回
      <code>2004 UNSUPPORTED_PARAM</code>，不会影响已实现的通道。idle/未 Arm 时固件只记录目标角度、不输出 PWM，
      Arm 后才按门控生效。路数保存在本机浏览器（换端口不丢）。
    </p>
    </template>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.page-h { display: flex; justify-content: space-between; align-items: flex-start; gap: 16px; }
.page-h h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; max-width: 760px; font-size: 12.5px; color: var(--tx3); line-height: 1.6; }
.page-h code, .note code { font-family: var(--mono); font-size: 11.5px; }
.count { display: flex; align-items: center; gap: 8px; padding: 5px 8px; border: 1px solid var(--bd); border-radius: 10px; background: var(--panel); }
.cnum { min-width: 58px; text-align: center; font-size: 12px; color: var(--tx3); }
.cnum strong { font-size: 17px; color: var(--tx); }
.step { width: 28px; height: 28px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 16px; line-height: 1; cursor: pointer; }
.step:hover:not(:disabled) { border-color: var(--ac); color: var(--ac-tx); }
.step:disabled { opacity: .4; cursor: default; }
.hright { display: flex; align-items: center; gap: 10px; }
.mode { font-size: 11px; padding: 4px 9px; border-radius: 999px; background: var(--panel2); color: var(--tx3); border: 1px solid var(--bd); white-space: nowrap; }
.mode.ctrl { background: var(--ac-tint); color: var(--ac-tx); border-color: var(--ac); }
.dur { display: flex; align-items: center; gap: 8px; }
.summary { display: grid; grid-template-columns: repeat(auto-fit, minmax(190px, 1fr)); gap: 12px; }
.card { display: flex; flex-direction: column; gap: 3px; padding: 12px 14px; border: 1px solid var(--bd); border-radius: var(--radius); background: var(--panel); box-shadow: var(--sh); }
.card.warnish { border-color: color-mix(in srgb, var(--err) 45%, var(--bd)); }
.k { font-size: 11px; color: var(--tx3); }
.card strong { font-size: 18px; color: var(--tx); }
.card strong small { font-size: 11px; color: var(--tx3); font-weight: 400; }
.s { font-size: 11px; color: var(--tx3); }
.panel { border: 1px solid var(--bd); border-radius: var(--radius); background: var(--panel); box-shadow: var(--sh); overflow: hidden; }
.ph { display: flex; justify-content: space-between; align-items: baseline; gap: 10px; padding: 11px 14px; background: var(--panel2); border-bottom: 1px solid var(--bd); }
.ph h3 { margin: 0; font-size: 13px; font-weight: 650; }
.mini { font-size: 11px; color: var(--tx3); }
.grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(250px, 1fr)); gap: 12px; padding: 14px; }
.servo { display: flex; flex-direction: column; gap: 9px; padding: 12px; border: 1px solid var(--bd); border-radius: 10px; background: var(--panel2); }
.servo.missing { opacity: .72; border-style: dashed; }
.sh { display: flex; justify-content: space-between; align-items: baseline; gap: 8px; }
.sh b { font-size: 12.5px; color: var(--tx); }
.sh .mono { font-size: 10.5px; color: var(--tx3); }
.readout { display: flex; align-items: baseline; justify-content: space-between; gap: 8px; }
.readout strong { font-size: 25px; line-height: 1; color: var(--tx); }
.readout strong small { font-size: 12px; color: var(--tx3); margin-left: 1px; }
.tag { font-size: 10.5px; padding: 3px 7px; border-radius: 999px; white-space: nowrap; }
.tag.idle { color: var(--tx3); background: var(--panel); border: 1px solid var(--bd); }
.tag.ok { color: var(--ok-tx, var(--ac-tx)); background: var(--ac-tint); border: 1px solid var(--ac); }
.tag.bad { color: var(--err-tx); background: color-mix(in srgb, var(--err) 12%, var(--panel)); border: 1px solid color-mix(in srgb, var(--err) 45%, var(--bd)); }
.range { width: 100%; accent-color: var(--ac); }
.nrow { display: flex; align-items: center; gap: 7px; flex-wrap: wrap; }
.num { width: 72px; padding: 5px 8px; border: 1px solid var(--bd2); border-radius: 7px; background: var(--panel); color: var(--tx); font: 12.5px var(--mono); }
.num.bad { border-color: var(--err); color: var(--err-tx); }
.num:focus { outline: 2px solid var(--ac); outline-offset: -1px; }
.unit { font-size: 11.5px; color: var(--tx3); }
.quick { display: flex; gap: 4px; flex-wrap: wrap; }
.chip { padding: 3px 7px; border-radius: 6px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx3); font: 10.5px var(--mono); cursor: pointer; }
.chip:hover:not(:disabled) { border-color: var(--ac); color: var(--ac-tx); }
.chip.on { border-color: var(--ac); background: var(--ac-tint); color: var(--ac-tx); }
.chip:disabled { opacity: .35; cursor: default; }
.ffoot { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; padding: 12px 14px; border-top: 1px solid var(--bd); background: var(--panel2); }
.btn { padding: 7px 14px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 12.5px; cursor: pointer; }
.btn:hover:not(:disabled) { border-color: var(--ac); color: var(--ac-tx); }
.btn:disabled { opacity: .45; cursor: default; }
.btn.primary { border-color: var(--ac); background: var(--ac-tint); color: var(--ac-tx); font-weight: 600; }
.btn.primary:hover:not(:disabled) { background: var(--ac); color: var(--ac-on); }
.hint { font-size: 11.5px; color: var(--tx3); line-height: 1.5; }
.note { margin: 0; font-size: 11.5px; color: var(--tx3); line-height: 1.6; }
.mono { font-family: var(--mono); }
@media (max-width: 720px) {
  .page-h { flex-direction: column; }
  .grid { grid-template-columns: 1fr; }
}
</style>
