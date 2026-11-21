<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref, watch } from 'vue'
import { useDevice } from '../stores/device'
import type { DevicePreset, Performance } from '../types/protocol'

const dev = useDevice()
const rate = reactive({ hz: dev.reportHz || 20 })
const perf = reactive<Performance>({
  commandTimeoutMs: 500,
  commandRetries: 1,
  linkConnectTimeoutMs: 5000,
  linkLossTimeoutMs: 3000,
  batchLimit: 16,
  telemetryBatchMs: 50,
  reconnectAttempts: 3,
  reconnectIntervalMs: 2000,
  readbackShowMs: 5000,
  paramSetTimeoutMs: 3000,
})

watch(
  () => dev.perf,
  (p) => {
    if (p) Object.assign(perf, p)
  },
  { immediate: true },
)
watch(
  () => dev.reportHz,
  (hz) => {
    if (hz) rate.hz = hz
  },
)

const FIELDS: { key: keyof Performance; label: string; unit: string; hint: string }[] = [
  { key: 'commandTimeoutMs', label: '命令应答超时', unit: 'ms', hint: '超时后重试一次，总耗时上限约 2 倍' },
  { key: 'commandRetries', label: '超时重试次数', unit: '次', hint: '仅超时重试；拒绝结果不重试' },
  { key: 'linkConnectTimeoutMs', label: '链路连接超时', unit: 'ms', hint: '' },
  { key: 'linkLossTimeoutMs', label: '链路失联判定', unit: 'ms', hint: '超过此时长无数据 → 5006' },
  { key: 'batchLimit', label: '单批上限', unit: '项', hint: 'R15：最多 16 项' },
  { key: 'telemetryBatchMs', label: '遥测合批窗口', unit: 'ms', hint: '按窗口聚合后推给前端' },
  { key: 'reconnectAttempts', label: '自动重连次数', unit: '次', hint: '' },
  { key: 'reconnectIntervalMs', label: '重连间隔', unit: 'ms', hint: '' },
  { key: 'readbackShowMs', label: '回读展示时长', unit: 'ms', hint: '' },
  { key: 'paramSetTimeoutMs', label: '参数集操作超时', unit: 'ms', hint: '' },
]

const rateValid = computed(() => Number.isInteger(rate.hz) && rate.hz >= 1 && rate.hz <= 100)

function connectSim() {
  void dev.connectLink('sim')
}
function connectPort(p: string) {
  void dev.connectLink('com', p)
}
function connectBle(target: string) {
  void dev.connectLink('ble', target)
}
/** Manual entry, for a module that has not shown up in a scan (or is connected already). */
const bleManual = ref('')
const bleManualValid = computed(() => bleManual.value.trim().length >= 3)
function connectBleManual() {
  if (bleManualValid.value) connectBle(bleManual.value.trim())
}

// --- 设备快捷启动: model + link presets, started by restarting the backend ---------------
type PresetKind = 'sim' | 'com' | 'ble'
const presets = ref<DevicePreset[]>([])
const presetDraft = reactive<{ name: string; model: string; kind: PresetKind; target: string }>({
  name: '',
  model: dev.table?.model ?? '',
  kind: 'ble',
  target: '',
})
watch(
  () => dev.table?.model,
  (m) => {
    if (m && !presetDraft.model) presetDraft.model = m
  },
)

onMounted(async () => {
  const list = await dev.getDevicePresets()
  if (list) presets.value = list
})

function persistPresets() {
  void dev.setDevicePresets(presets.value)
}

const presetValid = computed(
  () =>
    presetDraft.name.trim().length > 0 &&
    presetDraft.model.trim().length > 0 &&
    (presetDraft.kind === 'sim' || presetDraft.target.trim().length > 0),
)

function addPreset() {
  if (!presetValid.value) return
  presets.value.push({
    id: `${Date.now()}-${Math.random().toString(16).slice(2)}`,
    name: presetDraft.name.trim(),
    model: presetDraft.model.trim(),
    kind: presetDraft.kind,
    target: presetDraft.kind === 'sim' ? '' : presetDraft.target.trim(),
  })
  presetDraft.name = ''
  presetDraft.target = ''
  persistPresets()
}

function removePreset(id: string) {
  presets.value = presets.value.filter((p) => p.id !== id)
  persistPresets()
}

function launchPreset(p: DevicePreset) {
  void dev.relaunchDevice({
    model: p.model,
    kind: p.kind,
    target: p.kind === 'sim' ? undefined : p.target,
  })
}

// --- live performance panel (AC-23 / R15) -------------------------------------------------
const fps = ref(0)
let raf = 0
let frames = 0
let fpsStart = 0

function tick(ts: number) {
  if (!fpsStart) fpsStart = ts
  frames++
  if (ts - fpsStart >= 1000) {
    fps.value = Math.round((frames * 1000) / (ts - fpsStart))
    frames = 0
    fpsStart = ts
  }
  raf = requestAnimationFrame(tick)
}
onMounted(() => {
  raf = requestAnimationFrame(tick)
})
onUnmounted(() => cancelAnimationFrame(raf))

const writeBudget = computed(() => {
  const p = dev.perf
  return (p?.commandTimeoutMs ?? 500) * ((p?.commandRetries ?? 1) + 1)
})
const writeOk = computed(() => !!dev.lastWrite && dev.lastWrite.ms <= writeBudget.value)
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>设置</h1>
        <p>链路、上报频率与性能参数。性能值保存到 <code>settings/performance.json</code>，后端会做范围钳制并回报说明。</p>
      </div>
    </header>

    <div class="cols">
      <section class="panel wide">
        <header class="ph"><h3>设备快捷启动</h3><span class="mini">按设备保存型号与链路，点击即启动</span></header>
        <div class="body">
          <p class="hint">
            型号决定参数表（pdef / 门禁 / 遥测表），只能在启动时切换：点「启动」会重启本地后端并刷新页面，
            当前链路会断开约 3–10 秒。启动项保存在配置目录的 <code>devices.json</code>，换端口/换浏览器都不会丢。
          </p>
          <div class="row">
            <input v-model="presetDraft.name" class="inp" placeholder="名称，如 小车-BT24" />
            <input v-model="presetDraft.model" class="inp sm" placeholder="型号" list="model-options" />
            <datalist id="model-options">
              <option value="BT24" />
              <option value="HC-05" />
              <option value="JDY-31" />
              <option value="HC-04" />
            </datalist>
            <select v-model="presetDraft.kind" class="inp sm" aria-label="链路类型">
              <option value="ble">BLE</option>
              <option value="com">串口</option>
              <option value="sim">模拟</option>
            </select>
            <input
              v-if="presetDraft.kind !== 'sim'"
              v-model="presetDraft.target"
              class="inp"
              :placeholder="presetDraft.kind === 'ble' ? 'BT24 或 48:87:2D:C0:BE:E0' : 'COM5'"
            />
            <button class="btn" :disabled="!presetValid" @click="addPreset">添加</button>
          </div>
          <ul v-if="presets.length" class="ports">
            <li v-for="p in presets" :key="p.id">
              <span class="pname">
                <b>{{ p.name }}</b>
                <span class="mini">{{ p.model }} · {{ p.kind === 'sim' ? '模拟固件' : p.target }}</span>
              </span>
              <button class="btn" :disabled="dev.relaunching" @click="launchPreset(p)">
                {{ dev.relaunching ? '重启中…' : '启动' }}
              </button>
              <button class="btn" :disabled="dev.relaunching" @click="removePreset(p.id)">删除</button>
            </li>
          </ul>
          <p v-else class="hint">还没有启动项。添加后换设备不用再改命令行参数。</p>
        </div>
      </section>

      <section class="panel">
        <header class="ph"><h3>链路</h3><span class="mini">{{ dev.connected ? '已连接' : '未连接' }}</span></header>
        <div class="body">
          <div class="row">
            <button class="btn primary" :disabled="dev.connected" @click="connectSim">连接模拟设备</button>
            <button class="btn" :disabled="!dev.connected" @click="dev.disconnectLink()">断开</button>
            <button class="btn" @click="dev.listPorts()">枚举串口</button>
          </div>
          <p class="hint">模拟设备使用内置固件模型（HELLO / GET / SET / LIST / 遥测），用于无硬件联调。</p>
          <ul v-if="dev.ports.length" class="ports">
            <li v-for="p in dev.ports" :key="p.portName">
              <span class="mono">{{ p.portName }}</span>
              <span class="pname">{{ p.product ?? p.kind }}</span>
              <button class="mini-btn" :disabled="dev.connected" @click="connectPort(p.portName)">连接</button>
            </li>
          </ul>
          <p v-else class="hint">尚未枚举串口。</p>
          <p class="hint">后端只监听 127.0.0.1，并校验一次性 token 与 Origin（R34）。</p>
        </div>
      </section>

      <section class="panel">
        <header class="ph"><h3>BLE 模组</h3><span class="mini">DX-BT24 等透传模块</span></header>
        <div class="body">
          <div class="row">
            <button class="btn" :disabled="dev.connected || dev.bleScanning" @click="dev.scanBle()">
              {{ dev.bleScanning ? '扫描中…' : '扫描 BLE' }}
            </button>
          </div>
          <p class="hint">
            模块须上电且未被其他主机连接；服务 FFE0、通知/写入 FFE1。扫描结果按是否广播该服务排序。
          </p>
          <ul v-if="dev.bleDevices.length" class="ports">
            <li v-for="d in dev.bleDevices" :key="d.address">
              <span class="mono">{{ d.address }}</span>
              <span class="pname">
                {{ d.name ?? '(未广播名称)' }}
                <template v-if="d.rssi != null"> · {{ d.rssi }} dBm</template>
                <template v-if="d.advertisesService"> · FFE0</template>
              </span>
              <button
                class="mini-btn"
                :disabled="dev.connected"
                @click="connectBle(d.address)"
              >
                连接
              </button>
            </li>
          </ul>
          <p v-else class="hint">尚未扫描。若设备已连接过 Windows，可能不再广播，可手填名称或 MAC。</p>
          <div class="row">
            <input
              v-model="bleManual"
              class="inp"
              placeholder="BT24 或 00:11:22:33:44:55"
              :class="{ bad: bleManual.length > 0 && !bleManualValid }"
            />
            <button class="btn" :disabled="dev.connected || !bleManualValid" @click="connectBleManual">
              连接
            </button>
          </div>
          <p class="hint">
            串口与 BLE 二选一：BLE 模块不需要虚拟 COM 口。UUID 与其他模组不同时用
            <code>serve --ble … --ble-notify/--ble-write</code> 覆盖。
          </p>
        </div>
      </section>

      <section class="panel">
        <header class="ph"><h3>上报频率</h3><span class="mini">1 – 100 Hz</span></header>
        <div class="body">
          <div class="row">
            <input v-model.number="rate.hz" class="inp" type="number" min="1" max="100" step="1" :class="{ bad: !rateValid }" />
            <span class="unit">Hz</span>
            <button class="btn primary" :disabled="!dev.connected || !rateValid" @click="dev.setRate(rate.hz)">下发</button>
          </div>
          <p class="hint">{{ rateValid ? '下发后以设备回显值为准。' : '请输入 1–100 的整数，越界值不会发送。' }}</p>
          <div class="ratebox">
            <span>当前设备上报：</span><strong class="mono">{{ dev.reportHz || '—' }} Hz</strong>
          </div>
        </div>
      </section>

      <section class="panel wide">
        <header class="ph"><h3>运行状态</h3><span class="mini">实时采样 · R15 阈值</span></header>
        <div class="stats">
          <div class="stat">
            <span class="sk">界面帧率</span>
            <strong class="mono">{{ fps }} <small>fps</small></strong>
          </div>
          <div class="stat">
            <span class="sk">遥测批次</span>
            <strong class="mono">{{ dev.telemetryHz }} <small>批/秒</small></strong>
          </div>
          <div class="stat">
            <span class="sk">设备上报</span>
            <strong class="mono">{{ dev.reportHz || '—' }} <small>Hz</small></strong>
          </div>
          <div class="stat">
            <span class="sk">最近写入</span>
            <strong class="mono" :class="{ bad: dev.lastWrite && !writeOk }">
              {{ dev.lastWrite ? `${dev.lastWrite.id} · ${dev.lastWrite.ms} ms` : '—' }}
            </strong>
            <span class="fhint">{{ dev.lastWrite ? (writeOk ? `在 ${writeBudget} ms 预算内` : `超出 ${writeBudget} ms 预算`) : '尚未下发' }}</span>
          </div>
          <div class="stat">
            <span class="sk">最近整组</span>
            <strong class="mono">{{ dev.lastBatch ? `${dev.lastBatch.applied}/${dev.lastBatch.applied + dev.lastBatch.failed} · ${dev.lastBatch.elapsedMs} ms` : '—' }}</strong>
            <span class="fhint">{{ dev.lastBatch?.partial ? '部分生效' : dev.lastBatch ? '全部生效' : '尚未下发' }}</span>
          </div>
          <div class="stat">
            <span class="sk">原始帧</span>
            <strong class="mono">{{ dev.frames.length }} <small>条</small></strong>
            <span class="fhint">界面保留最近 300 帧</span>
          </div>
        </div>
      </section>

      <section class="panel wide">
        <header class="ph"><h3>性能</h3><span class="mini">R15 · 越界值会被钳制</span></header>
        <div class="grid2">
          <label v-for="f in FIELDS" :key="f.key" class="field">
            <span class="k">{{ f.label }}</span>
            <span class="v">
              <input v-model.number="perf[f.key]" class="inp sm" type="number" min="0" />
              <span class="unit">{{ f.unit }}</span>
            </span>
            <span v-if="f.hint" class="fhint">{{ f.hint }}</span>
          </label>
        </div>
        <div class="curve-opt">
          <label class="chk">
            <input
              type="checkbox"
              :checked="dev.downsample"
              @change="dev.setDownsample(($event.target as HTMLInputElement).checked)"
            />
            曲线抽稀（LTTB，最多 1200 点）
          </label>
          <span class="hint">R24：默认不抽稀；开启后仅影响绘图，不改变数据与非法点标记。</span>
        </div>
        <footer class="ffoot">
          <button class="btn primary" @click="dev.savePerf({ ...perf })">保存性能设置</button>
          <span class="hint">保存后立即生效，无需重启。</span>
        </footer>
      </section>

      <section class="panel">
        <header class="ph"><h3>外观</h3><span class="mini">本地记忆</span></header>
        <div class="body">
          <div class="row">
            <button class="btn" @click="dev.toggleTheme()">{{ dev.theme === 'dark' ? '切换到浅色' : '切换到深色' }}</button>
            <div class="swatches">
              <button v-for="a in ['cyan', 'mint', 'mist']" :key="a" class="sw" :class="[a, { on: dev.accent === a }]" @click="dev.setAccent(a)" />
            </div>
          </div>
          <p class="hint">主题与强调色仅保存在浏览器 localStorage，不影响后端配置。</p>
        </div>
      </section>
    </div>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.page-h h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; font-size: 12.5px; color: var(--tx3); }
.page-h code { font-family: var(--mono); font-size: 11.5px; }
.cols { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 16px; align-items: start; }
.panel { background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); overflow: hidden; }
.panel.wide { grid-column: 1 / -1; }
.ph { display: flex; justify-content: space-between; align-items: baseline; padding: 11px 14px; background: var(--panel2); border-bottom: 1px solid var(--bd); }
.ph h3 { margin: 0; font-size: 13px; font-weight: 650; }
.mini { font-size: 11px; color: var(--tx3); }
.body { padding: 14px; display: flex; flex-direction: column; gap: 10px; }
.row { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
.btn { padding: 6px 12px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 12px; cursor: pointer; }
.btn:hover:not(:disabled) { border-color: var(--ac); color: var(--ac-tx); }
.btn:disabled { opacity: .45; cursor: default; }
.btn.primary { border-color: var(--ac); background: var(--ac-tint); color: var(--ac-tx); font-weight: 600; }
.btn.primary:hover:not(:disabled) { background: var(--ac); color: var(--ac-on); }
.hint { margin: 0; font-size: 11.5px; color: var(--tx3); line-height: 1.6; }
.inp { width: 120px; padding: 6px 9px; border: 1px solid var(--bd2); border-radius: 7px; background: var(--panel); color: var(--tx); font: 12.5px var(--mono); }
.inp.sm { width: 92px; }
.inp.bad { border-color: var(--err); color: var(--err-tx); }
.inp:focus { outline: 2px solid var(--ac); outline-offset: -1px; }
.unit { font-size: 11.5px; color: var(--tx3); }
.ports { list-style: none; margin: 0; padding: 0; border: 1px solid var(--bd); border-radius: 8px; overflow: hidden; }
.ports li { display: flex; gap: 10px; align-items: center; padding: 7px 10px; font-size: 12px; border-bottom: 1px solid var(--bd); }
.ports li:last-child { border-bottom: 0; }
.pname { color: var(--tx3); flex: 1; }
.pname .mini { margin-left: 8px; }
.mini-btn { padding: 3px 9px; border-radius: 6px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 11px; cursor: pointer; }
.ratebox { display: flex; gap: 6px; align-items: baseline; padding: 9px 11px; border-radius: 8px; background: var(--panel2); border: 1px solid var(--bd); font-size: 12px; color: var(--tx3); }
.ratebox strong { color: var(--tx); font-size: 14px; }
.grid2 { display: grid; grid-template-columns: repeat(auto-fit, minmax(250px, 1fr)); gap: 12px 18px; padding: 14px; }
.field { display: flex; flex-direction: column; gap: 4px; }
.field .k { font-size: 12px; color: var(--tx2); }
.field .v { display: flex; gap: 6px; align-items: center; }
.fhint { font-size: 10.5px; color: var(--tx3); }
.ffoot { display: flex; gap: 12px; align-items: center; padding: 12px 14px; border-top: 1px solid var(--bd); background: var(--panel2); }
.swatches { display: flex; gap: 6px; margin-left: 6px; }
.sw { width: 20px; height: 20px; border-radius: 50%; border: 2px solid var(--panel); box-shadow: 0 0 0 1px var(--bd2); cursor: pointer; }
.sw.cyan { background: #5cc8d6; } .sw.mint { background: #6fd1b8; } .sw.mist { background: #7fb3e0; }
.sw.on { box-shadow: 0 0 0 2px var(--ac); }
.mono { font-family: var(--mono); }
.chk { display: inline-flex; gap: 8px; align-items: center; font-size: 12.5px; color: var(--tx2); cursor: pointer; }
.curve-opt { display: flex; flex-direction: column; gap: 4px; padding: 10px 14px 0; }
.chk input { accent-color: var(--ac); }
.stats { display: grid; grid-template-columns: repeat(auto-fit, minmax(160px, 1fr)); gap: 1px; background: var(--bd); }
.stat { display: flex; flex-direction: column; gap: 3px; padding: 12px 14px; background: var(--panel); }
.sk { font-size: 11px; color: var(--tx3); }
.stat strong { font-size: 14px; color: var(--tx); }
.stat strong small { font-size: 10.5px; color: var(--tx3); font-weight: 400; }
.stat strong.bad { color: var(--err-tx); }
@media (max-width: 1100px) { .cols { grid-template-columns: 1fr; } }
</style>
