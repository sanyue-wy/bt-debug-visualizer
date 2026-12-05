<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { useDevice } from '../stores/device'
import { uiMotorNum } from '../utils/ids'
import GroupPanel from '../components/GroupPanel.vue'
import LiveChart from '../components/LiveChart.vue'
import { itemsOf, matchGroups } from '../utils/params'

const dev = useDevice()

/** Which groups belong to the PID page is decided by the loaded table's group names. */
const panels = computed(() => {
  let groups = matchGroups(dev.params, /位置|速度|PID/i)
  if (!groups.length) groups = dev.groups.slice(0, 2)
  return groups
    .filter((g) => dev.params.some((p) => p.group === g))
    .map((g) => ({ group: g, items: itemsOf(dev.params, g) }))
})

/**
 * Only what the operator is watching: the target and the measured value of the selected mode.
 * `0x11` follows the last `0x32` command (firmware), and `target`/`measured` are always the same
 * quantity (mm/s in speed mode, mm in position mode) — so two series are enough, and they match
 * whichever motor was commanded last.
 */
/** The two channels this page needs: single-motor loop (0x11) and servo/lift position (0x12). */
const PID_CHANNELS = [17, 18]
/**
 * Subscribe them on demand. The device only streams a channel while it is subscribed, so without
 * this the chart stays empty until the operator happens to click 订阅 on the workbench page.
 */
function ensureTelemetry() {
  if (dev.connected) void dev.subscribeTelemetry(PID_CHANNELS)
}
onMounted(ensureTelemetry)

const chartIds = computed(() => {
  const m = cmdMotor.value
  // The lift publishes its position on `0x12` (`lift_tgt_mm` / `lift_pos_mm`) even while `0x11`
  // still reports motor 0, so a position run can be watched without waiting for 0x11 support.
  if (m && m.kind === 'lift' && cmd.mode === 2) {
    const lift = ['lift_tgt_mm', 'lift_pos_mm'].filter((id) => dev.channels.includes(id))
    if (lift.length === 2) return lift
  }
  const ids = ['target', 'measured'].filter((id) => dev.channels.includes(id))
  return ids.length ? ids : ['target', 'measured']
})

/* ── manual target command (send a speed or a position, watch the loop on the chart) ─────── */

const motors = computed(() => dev.profile?.motors ?? [])
const liftId = computed(() => motors.value.find((m) => m.id === 4)?.id ?? motors.value[0]?.id ?? 0)
const cmd = reactive({ motorId: 0, mode: 1, value: 5, timeoutMs: 4000 })
const cmdBusy = ref(false)
const hasBoardDiagnostics = computed(() => ['BD_READY', 'PID_PENDING'].every((id) => dev.params.some((p) => p.id === id)))
const readingBoard = ref(false)
const boardSnapshot = ref('尚未读取')
async function readBoardReadiness() {
  if (!dev.connected || readingBoard.value) return
  readingBoard.value = true
  boardSnapshot.value = '读取中（不会发送运动）'
  try {
    const pending = await dev.readParam('PID_PENDING', true)
    const ready = await dev.readParam('BD_READY', true)
    const snapshot = pending == null || ready == null ? '未知（旧固件可能不支持）'
      : ready === 1 && pending === 0 ? '就绪快照；仍须确认无急停 / 故障后人工发起动作'
      : `未就绪快照：BD_READY=${ready} / PID_PENDING=${pending}`
    boardSnapshot.value = `${snapshot} · ${new Date().toLocaleTimeString()}`
  } finally {
    readingBoard.value = false
  }
}
/** Two collapsible parameter lists: position loop and speed loop. */
const collapsed = reactive<Record<string, boolean>>({})
/** Keep the selection valid once the profile arrives. */
const cmdMotor = computed(() => motors.value.find((m) => m.id === cmd.motorId) ?? motors.value[0] ?? null)
if (cmd.motorId === 0) cmd.motorId = liftId.value
const cmdRange = computed(() => {
  const m = cmdMotor.value
  if (!m) return null
  return cmd.mode === 2 ? m.limits.positionMm : m.limits.speedMmps
})
const cmdOk = computed(() => {
  const r = cmdRange.value
  const v = cmd.value
  return !!cmdMotor.value && cmdMotor.value.modes.includes(cmd.mode) && !!r &&
    Number.isFinite(v) && v >= r.min && v <= r.max
})
const cmdEnabled = computed(() => dev.capsAllow(0x32) && dev.connected && !cmdBusy.value)

async function sendTarget() {
  ensureTelemetry()
  const m = cmdMotor.value
  if (!m || !cmdOk.value || !cmdEnabled.value) return
  cmdBusy.value = true
  try {
    await dev.motorCtrl({ motorId: m.id, mode: cmd.mode, target: cmd.value, timeoutMs: cmd.timeoutMs })
  } finally {
    cmdBusy.value = false
  }
}

async function sendStop() {
  const m = cmdMotor.value
  if (!m || !dev.capsAllow(0x32) || !dev.connected) return
  cmdBusy.value = true
  try {
    await dev.motorCtrl({ motorId: m.id, mode: 0, target: 0, timeoutMs: 0 })
  } finally {
    cmdBusy.value = false
  }
}

</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>电机 PID</h1>
        <p>选电机与模式 → 发目标 → 在上方曲线看目标/实测的跟随；六个环参数在左侧，可折叠。</p>
        <p>PID 回读一致只表示固件 RAM 期望值已接收，不证明电机板已应用或写入 Flash。State / Busy 拒绝不会自动重发运动。</p>
      </div>
    </header>

    <p v-if="hasBoardDiagnostics">
      <button class="btn" :disabled="!dev.connected || readingBoard" @click="readBoardReadiness">{{ readingBoard ? '读取中…' : '读取电机板就绪状态' }}</button>
      {{ boardSnapshot }}。快照不是持续就绪保证，也不是 Flash 回读确证；不会自动重试或启动运动。
    </p>

    <div class="pid-layout">
      <!-- 左侧：两个可折叠的参数列表（位置环 / 速度环） -->
      <aside class="rail">
        <section v-for="p in panels" :key="p.group" class="rail-sec">
          <button class="rail-h" @click="collapsed[p.group] = !collapsed[p.group]">
            <span>{{ p.group }}</span>
            <span class="mono">{{ collapsed[p.group] ? '▸' : '▾' }}</span>
          </button>
          <div v-show="!collapsed[p.group]" class="rail-body">
            <GroupPanel :title="p.group" :group="p.group" :items="p.items" :note="`共 ${p.items.length} 项`" />
          </div>
        </section>
        <p v-if="!panels.length" class="empty">参数表里没有位置环/速度环分组。</p>
      </aside>

      <!-- 右侧：目标指令 + 跟随曲线 -->
      <main class="main">
        <section class="cmdbar">
          <label>电机
            <select v-model.number="cmd.motorId" class="mono">
              <option v-for="m in motors" :key="m.id" :value="m.id">
                {{ uiMotorNum(m.id) }} · {{ m.name || m.kind }}（线缆 {{ m.id }}）
              </option>
            </select>
          </label>
          <label>模式
            <select v-model.number="cmd.mode">
              <option :value="1" :disabled="cmdMotor ? !cmdMotor.modes.includes(1) : false">速度 (mm/s)</option>
              <option :value="2" :disabled="cmdMotor ? !cmdMotor.modes.includes(2) : false">位置 (mm)</option>
            </select>
          </label>
          <label>目标
            <input class="num" type="number" step="0.5" v-model.number="cmd.value" />
            <template v-if="cmdRange">（{{ cmdRange.min }}–{{ cmdRange.max }}）</template>
          </label>
          <label>超时 <input class="num" type="number" min="0" step="500" v-model.number="cmd.timeoutMs" /> ms（0 的执行时限由固件决定，保护和看门狗仍有效）</label>
          <button class="btn" :disabled="!cmdOk || !cmdEnabled" @click="sendTarget()">发送目标</button>
          <button class="btn danger" :disabled="!cmdEnabled" @click="sendStop()">停止</button>
          <span v-if="cmdBusy" class="mini">发送中…</span>
        </section>

        <LiveChart
          :title="`${cmd.mode === 2 ? '位置' : '速度'}跟随 · 电机 ${cmdMotor ? uiMotorNum(cmdMotor.id) : '—'}`"
          :ids="chartIds"
          :max="2"
          :height="360"
        />
      </main>
    </div>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.page-h { display: flex; justify-content: space-between; align-items: flex-start; gap: 20px; flex-wrap: wrap; }
h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; font-size: 12.5px; color: var(--tx3); }
.gains { display: flex; gap: 8px; flex-wrap: wrap; }
.gain { display: flex; flex-direction: column; gap: 1px; padding: 6px 11px; border-radius: 9px; border: 1px solid var(--bd); background: var(--panel); min-width: 78px; }
.gain .k { font-size: 10.5px; color: var(--tx3); }
.gain .v { font-size: 14px; color: var(--tx); }
.pid-layout { display: flex; gap: 16px; align-items: flex-start; }
.rail { flex: 0 0 430px; display: flex; flex-direction: column; gap: 12px; }
.main { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 14px; }
.rail-sec { border: 1px solid var(--bd); border-radius: var(--radius); background: var(--panel); overflow: hidden; }
.rail-h { width: 100%; display: flex; justify-content: space-between; align-items: center; padding: 9px 12px; background: var(--panel2); border: 0; border-bottom: 1px solid var(--bd); font-size: 12.5px; font-weight: 650; color: var(--tx); cursor: pointer; }
.rail-body { padding: 2px; }
@media (max-width: 1200px) { .pid-layout { flex-direction: column; } .rail { flex: 1 1 auto; width: 100%; } }
.mono { font-family: var(--mono); }
.cmdbar { display: flex; gap: 14px; flex-wrap: wrap; align-items: center; padding: 10px 14px; border: 1px solid var(--bd); border-radius: var(--radius); background: var(--panel2); }
.cmdbar label { display: inline-flex; align-items: center; gap: 6px; font-size: 12px; color: var(--tx2); }
.cmdbar .num { width: 84px; }
.mini { font-size: 11px; color: var(--tx3); }
.empty { color: var(--tx3); font-size: 13px; }
</style>
