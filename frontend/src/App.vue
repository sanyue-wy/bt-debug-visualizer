<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { routes } from './router'
import { useDevice } from './stores/device'
import ConfirmDialog from './components/ConfirmDialog.vue'
import Toasts from './components/Toasts.vue'
import { fmtTime } from './utils/params'
import { CAP_ESTOP } from './types/protocol'

const dev = useDevice()
const nav = routes.filter((r) => r.name)
const showDetail = ref(false)
const acc = ['cyan', 'mint', 'mist']

const statusTone = computed(() => {
  if (!dev.connected) return 'off'
  if (dev.state === 'fault') return 'err'
  if (dev.state === 'calibrating') return 'warn'
  return 'ok'
})

const ps = computed(() => dev.status?.pset ?? null)
const versionHint = computed(() => {
  if (!ps.value) return '未建集'
  if (dev.status?.versionMismatch) return `v${ps.value.version} ≠ 设备 v${dev.status.devicePsetVersion}`
  return `v${ps.value.version}`
})

const recent = computed(() => dev.events.slice(0, 7))

/* ── v1.3 top bar ─────────────────────────────────────────────────────────────────────── */

/** ESTOP is offered only when the HELLO-negotiated caps carry CAP_ESTOP (rule 1). */
const estopSupported = computed(() => dev.v13Ready && dev.capsHas(CAP_ESTOP))
/** Disabled-but-visible on v1.2 / malformed tail (contract rule 6). */
const estopDisabledHint = computed(() => (dev.capsFallback ? '当前固件不支持（v1.2 兼容模式）' : '当前固件不支持'))

const linkLabel = computed(() => {
  if (dev.linkName) return dev.linkName
  switch (dev.linkType) {
    case 'ble':
      return 'BLE'
    case 'serial':
      return '串口'
    case 'mock':
      return '模拟'
    default:
      return '—'
  }
})

const capsBanner = computed(() => {
  if (dev.capsWarning) return dev.capsWarning
  if (dev.caps > 0 && !dev.deviceModel) return '未知机型：动作范围已按保守默认限幅（开环 ≤ 20%、速度 ≤ 200 mm/s）'
  return null
})

/** All action buttons blur after click so a stray Space never re-fires them. */
function blurActive() {
  const el = document.activeElement as HTMLElement | null
  if (el && el !== document.body) el.blur()
}

function doEstop() {
  if (!estopSupported.value) return
  void dev.estopSend()
  blurActive()
}

/** Esc triggers ESTOP; bound in the capture phase so nothing eats the key first. */
function onKeydown(e: KeyboardEvent) {
  if (e.key !== 'Escape') return
  if (!estopSupported.value) return
  e.preventDefault()
  e.stopPropagation()
  doEstop()
}

onMounted(() => {
  dev.start()
  window.addEventListener('keydown', onKeydown, true)
})
onBeforeUnmount(() => {
  dev.stop()
  window.removeEventListener('keydown', onKeydown, true)
})

function quickDiff() {
  void dev.diffNow()
  void dev.refresh()
}
</script>

<template>
  <div class="shell">
    <header class="top">
      <div class="brand">
        <span class="logo" />
        <div>
          <strong>BT Debug Visualizer</strong>
          <span class="sub">蓝牙模块调试上位机</span>
        </div>
      </div>

      <span class="pill" :class="statusTone">
        <span class="dot" /> {{ dev.connected ? '链路已连接' : dev.wsOpen ? '等待设备' : '后端未连接' }}
      </span>
      <span class="model">{{ dev.table?.model ?? '—' }}<template v-if="dev.table?.businessType"> · {{ dev.table.businessType }}</template></span>
      <span class="linkchip" :class="dev.linkType ?? 'off'" title="链路类型（来自 link 事件，直接显示）">{{ linkLabel }}</span>
      <span class="badge" :class="dev.state">{{ dev.stateWithReason }}</span>
      <span v-if="!dev.connected" class="hint">在「设置 → 链路」连接模拟设备或串口</span>

      <div class="spacer" />

      <div class="latency" title="纯 PING RTT 与三段动作延迟（sent→ack→motion）">
        <span class="seg"><em>RTT</em><b class="mono">{{ dev.latency.pingRttMs ?? '—' }}</b></span>
        <span class="seg"><em>发→ACK</em><b class="mono">{{ dev.latency.sentToAckMs ?? '—' }}</b></span>
        <span class="seg"><em>ACK→动</em><b class="mono">{{ dev.latency.ackToMotionMs ?? '—' }}</b></span>
        <span class="seg"><em>发→动</em><b class="mono">{{ dev.latency.sentToMotionMs ?? '—' }}</b></span>
        <span class="unit">ms</span>
      </div>

      <button
        class="estop"
        :class="{ armed: estopSupported, off: !estopSupported }"
        :disabled="!estopSupported"
        :title="estopSupported ? '急停（Esc）' : estopDisabledHint"
        @click="doEstop"
      >
        <span class="glyph">■</span> 急停
      </button>

      <button class="icon-btn" title="连接与设备详情" @click="showDetail = !showDetail">详情</button>
      <button class="icon-btn" title="切换深浅主题" @click="dev.toggleTheme">{{ dev.theme === 'dark' ? '☀' : '☾' }}</button>
      <div class="accents">
        <button
          v-for="a in acc"
          :key="a"
          class="accent"
          :class="[a, { on: dev.accent === a }]"
          :title="`强调色 ${a}`"
          @click="dev.setAccent(a)"
        />
      </div>
      <router-link to="/settings" class="icon-btn">设置</router-link>
    </header>

    <div v-if="dev.estop || capsBanner" class="alertbar" :class="{ danger: !!dev.estop }">
      <template v-if="dev.estop">
        <span class="tag">{{ dev.estop.reason >= 0x10 ? '故障锁存' : '急停' }}</span>
        <span class="txt">
          {{ dev.estop.source === 'host' ? '上位机触发' : '设备上报' }} · {{ dev.estop.reasonLabel }}
          <span class="mono">(0x{{ dev.estop.reason.toString(16).padStart(2, '0') }})</span>
          · 运动已锁存，需在「整车」点「复位急停」
        </span>
        <button class="ab-close" @click="dev.dismissEstop()">知道了</button>
      </template>
      <template v-else>
        <span class="tag warn">提示</span>
        <span class="txt">{{ capsBanner }}</span>
      </template>
    </div>

    <aside class="side">
      <router-link v-for="r in nav" :key="r.path" :to="r.path" class="nav">
        {{ r.name }}
      </router-link>
      <div class="side-foot">
        <div class="ver">版本 {{ versionHint }}</div>
        <div class="ws" :class="{ on: dev.wsOpen }">{{ dev.wsOpen ? '本地服务已连接' : '本地服务断开' }}</div>
      </div>
    </aside>

    <main class="main"><router-view /></main>

    <aside class="rail">
      <section class="card">
        <header class="card-h">
          <span>设备</span>
          <span class="mini" :class="statusTone">{{ dev.stateWithReason }}</span>
        </header>
        <dl class="kv">
          <dt>型号</dt><dd>{{ dev.table?.model ?? '—' }}</dd>
          <dt>UID</dt><dd class="mono">{{ dev.uid || '—' }}</dd>
          <dt>协议</dt><dd class="mono">v{{ dev.status?.hello?.protoVer ?? '—' }}</dd>
          <dt>固件</dt><dd class="mono">{{ dev.status?.hello?.fwVer ?? '—' }}</dd>
          <dt>参数集</dt>
          <dd class="mono">
            {{ ps ? ps.name : '尚未新建' }}
            <span v-if="ps" class="chip" :class="{ bad: dev.status?.versionMismatch }">v{{ ps.version }}</span>
            <span v-if="dev.status?.devicePsetVersion" class="mini">设备 v{{ dev.status.devicePsetVersion }}</span>
          </dd>
          <dt>上报</dt><dd class="mono">{{ dev.reportHz || '—' }} Hz</dd>
        </dl>
        <div v-if="dev.status?.needsCreate" class="rail-note">
          首次连接，本地还没有参数集。<router-link to="/paramsets">新建参数集</router-link>
        </div>
        <div v-else-if="dev.status?.versionMismatch" class="rail-note warn">
          本地与设备版本不一致，整组下发已锁定。<router-link to="/paramsets">查看差异</router-link>
        </div>
      </section>

      <section class="card">
        <header class="card-h"><span>快捷操作</span></header>
        <div class="quick">
          <button class="qbtn" :disabled="!dev.connected || dev.busy === 'read'" @click="dev.readAll()">读取全部参数</button>
          <button class="qbtn" :disabled="!ps || dev.busy === 'diff'" @click="quickDiff">回读差异</button>
          <button class="qbtn" :disabled="!dev.connected" @click="dev.saveFlash()">保存到 Flash</button>
          <button class="qbtn" :disabled="!dev.connected || dev.calib.phase === 'running'" @click="dev.calibrate()">
            {{ dev.calib.phase === 'running' ? '校准中…' : '零偏校准' }}
          </button>
        </div>
      </section>

      <section class="card grow">
        <header class="card-h">
          <span>实时事件</span>
          <router-link to="/logs" class="mini link">全部</router-link>
        </header>
        <ul class="evlist">
          <li v-for="(e, i) in recent" :key="i" :class="e.type">
            <span class="t mono">{{ fmtTime(e.t) }}</span>
            <span class="txt">{{ e.text }}</span>
            <span v-if="e.code" class="code mono">{{ e.code }}</span>
          </li>
          <li v-if="!recent.length" class="empty">暂无事件</li>
        </ul>
      </section>
    </aside>

    <transition name="pop">
      <div v-if="showDetail" class="detail-pop">
        <h4>连接详情</h4>
        <dl class="kv">
          <dt>后端 WS</dt><dd>{{ dev.wsOpen ? '已连接' : '断开' }}</dd>
          <dt>字节链路</dt><dd>{{ dev.connected ? '已连接' : '未连接' }}</dd>
          <dt>设备状态</dt><dd>{{ dev.state }}（{{ dev.stateWithReason }}）</dd>
          <dt>参数总数</dt><dd>{{ dev.params.length }}</dd>
          <dt>非法参数</dt><dd>{{ dev.illegal.size }}</dd>
          <dt>参数表业务</dt><dd>{{ dev.table?.businessType ?? '—' }}</dd>
          <dt>设备 UID</dt><dd class="mono" :title="dev.uid">{{ dev.uid ? dev.uid.slice(-8) : '—' }}</dd>
        </dl>
        <p class="mini">协议版本、UID、固件版本均来自设备 HELLO；左上角状态色只反映链路与设备上报状态。</p>
      </div>
    </transition>

    <Toasts />
    <ConfirmDialog />
  </div>
</template>

<style scoped>
.shell {
  display: grid; grid-template-rows: 60px auto 1fr; grid-template-columns: 196px minmax(0, 1fr) 320px;
  height: 100vh; background: var(--bg); color: var(--tx);
}
.top { grid-column: 1 / -1; grid-row: 1; display: flex; align-items: center; gap: 14px; padding: 0 20px; border-bottom: 1px solid var(--bd); background: var(--panel); }
.alertbar { grid-column: 1 / -1; grid-row: 2; display: flex; align-items: center; gap: 10px; padding: 7px 20px; background: var(--ac-tint); color: var(--ac-tx); border-bottom: 1px solid var(--bd); font-size: 12px; }
.alertbar.danger { background: color-mix(in srgb, var(--err) 14%, transparent); color: var(--err-tx); }
.alertbar .tag { font-weight: 700; padding: 2px 8px; border-radius: 6px; background: color-mix(in srgb, currentColor 16%, transparent); }
.alertbar .tag.warn { background: color-mix(in srgb, var(--warn) 20%, transparent); color: var(--warn-tx); }
.alertbar .txt { flex: 1; }
.ab-close { border: 1px solid currentColor; background: transparent; color: inherit; border-radius: 6px; padding: 3px 10px; font-size: 12px; cursor: pointer; }
.brand { display: flex; align-items: center; gap: 10px; min-width: 196px; }
.logo { width: 26px; height: 26px; border-radius: 8px; background: linear-gradient(135deg, var(--ac), var(--ac-h)); box-shadow: inset 0 0 0 1px rgba(255,255,255,.4); }
.brand strong { display: block; font-size: 14px; letter-spacing: .2px; }
.sub { display: block; font-size: 11px; color: var(--tx3); }
.pill { display: inline-flex; align-items: center; gap: 7px; padding: 5px 12px; border-radius: 999px; font-size: 12px; background: var(--panel2); color: var(--tx2); border: 1px solid var(--bd); }
.pill .dot { width: 7px; height: 7px; border-radius: 50%; background: var(--tx3); }
.pill.ok .dot { background: var(--ok); box-shadow: 0 0 0 3px color-mix(in srgb, var(--ok) 18%, transparent); }
.pill.warn .dot { background: var(--warn); }
.pill.err .dot { background: var(--err); }
.model { font-size: 12px; color: var(--tx3); }
.badge { padding: 4px 10px; border-radius: 6px; font-size: 12px; background: var(--ac-tint); color: var(--ac-tx); }
.badge.fault { background: color-mix(in srgb, var(--err) 14%, transparent); color: var(--err-tx); }
.badge.calibrating { background: color-mix(in srgb, var(--warn) 16%, transparent); color: var(--warn-tx); }
.badge.disconnected { background: var(--panel2); color: var(--tx3); }
.hint { font-size: 11px; color: var(--tx3); }
.spacer { flex: 1; }
.linkchip { font-size: 11px; padding: 3px 8px; border-radius: 6px; background: var(--panel2); color: var(--tx2); border: 1px solid var(--bd); }
.linkchip.ble { background: var(--ac-tint); color: var(--ac-tx); }
.linkchip.serial { background: color-mix(in srgb, var(--ok) 14%, transparent); color: var(--ok-tx); }
.latency { display: flex; align-items: center; gap: 8px; font-size: 11px; color: var(--tx3); }
.latency .seg { display: inline-flex; flex-direction: column; align-items: center; line-height: 1.15; }
.latency .seg em { font-style: normal; font-size: 9px; color: var(--tx3); }
.latency .seg b { font-size: 12px; color: var(--tx); }
.latency .unit { color: var(--tx3); }
.estop { display: inline-flex; align-items: center; gap: 6px; border: 1px solid color-mix(in srgb, var(--err) 40%, transparent); background: color-mix(in srgb, var(--err) 14%, transparent); color: var(--err-tx); font-weight: 650; border-radius: 8px; padding: 6px 14px; cursor: pointer; font-size: 13px; }
.estop.armed:hover { background: color-mix(in srgb, var(--err) 24%, transparent); }
.estop.off { opacity: .5; cursor: not-allowed; }
.estop .glyph { font-size: 11px; }
.icon-btn { border: 1px solid transparent; background: transparent; color: var(--tx2); padding: 5px 9px; border-radius: 7px; font-size: 13px; cursor: pointer; text-decoration: none; }
.icon-btn:hover { background: var(--panel2); border-color: var(--bd); }
.accents { display: flex; gap: 5px; }
.accent { width: 15px; height: 15px; border-radius: 50%; border: 2px solid var(--panel); box-shadow: 0 0 0 1px var(--bd2); cursor: pointer; padding: 0; }
.accent.cyan { background: #5cc8d6; } .accent.mint { background: #6fd1b8; } .accent.mist { background: #7fb3e0; }
.accent.on { box-shadow: 0 0 0 2px var(--ac); }
.side { grid-row: 3; grid-column: 1; border-right: 1px solid var(--bd); background: var(--panel); padding: 14px 12px; display: flex; flex-direction: column; gap: 3px; }
.nav { padding: 9px 12px; border-radius: 8px; color: var(--tx2); text-decoration: none; font-size: 13px; }
.nav:hover { background: var(--panel2); }
.nav.router-link-active { background: var(--ac-tint); color: var(--ac-tx); font-weight: 600; }
.side-foot { margin-top: auto; padding: 10px 8px; border-top: 1px solid var(--bd); font-size: 11px; color: var(--tx3); }
.ver { font-family: var(--mono); }
.ws { margin-top: 3px; }
.ws.on { color: var(--ok-tx); }
.main { grid-row: 3; grid-column: 2; overflow: auto; padding: 22px 24px; }
.rail { grid-row: 3; grid-column: 3; border-left: 1px solid var(--bd); background: var(--panel); padding: 16px; display: flex; flex-direction: column; gap: 14px; overflow: auto; }
.card { border: 1px solid var(--bd); border-radius: var(--radius); background: var(--panel); box-shadow: var(--sh); }
.card-h { display: flex; justify-content: space-between; align-items: center; padding: 10px 13px; border-bottom: 1px solid var(--bd); font-size: 12px; font-weight: 650; color: var(--tx2); background: var(--panel2); border-radius: var(--radius) var(--radius) 0 0; }
.mini { font-size: 11px; color: var(--tx3); font-weight: 400; }
.mini.link { color: var(--ac-tx); text-decoration: none; }
.mini.ok { color: var(--ok-tx); } .mini.warn { color: var(--warn-tx); } .mini.err { color: var(--err-tx); } .mini.off { color: var(--tx3); }
.kv { display: grid; grid-template-columns: 62px minmax(0, 1fr); gap: 6px 8px; margin: 0; padding: 12px 13px; font-size: 12px; }
.kv dt { color: var(--tx3); }
.kv dd { margin: 0; color: var(--tx); overflow-wrap: anywhere; }
.mono { font-family: var(--mono); font-size: 11.5px; }
.chip { display: inline-block; margin-left: 4px; padding: 0 6px; border-radius: 999px; background: var(--ac-tint); color: var(--ac-tx); font-family: var(--mono); font-size: 10.5px; }
.chip.bad { background: color-mix(in srgb, var(--err) 14%, transparent); color: var(--err-tx); }
.rail-note { padding: 9px 13px; font-size: 11.5px; color: var(--tx2); border-top: 1px dashed var(--bd); }
.rail-note.warn { color: var(--warn-tx); }
.rail-note a { color: var(--ac-tx); margin-left: 4px; }
.quick { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; padding: 12px; }
.qbtn { padding: 7px 8px; font-size: 12px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel2); color: var(--tx2); cursor: pointer; }
.qbtn:hover:not(:disabled) { border-color: var(--ac); color: var(--ac-tx); background: var(--ac-tint); }
.qbtn:disabled { opacity: .45; cursor: default; }
.grow { flex: 1; display: flex; flex-direction: column; min-height: 160px; }
.evlist { list-style: none; margin: 0; padding: 6px 0; overflow: auto; flex: 1; }
.evlist li { display: flex; gap: 8px; padding: 5px 13px; font-size: 11.5px; align-items: baseline; border-bottom: 1px dashed var(--bd); }
.evlist li:last-child { border-bottom: 0; }
.evlist .t { color: var(--tx3); flex: none; }
.evlist .txt { color: var(--tx2); overflow-wrap: anywhere; }
.evlist li.notice .txt, .evlist li.transaction .txt { color: var(--tx); }
.evlist .code { margin-left: auto; color: var(--err-tx); flex: none; }
.evlist .empty { color: var(--tx3); justify-content: center; }
.detail-pop { position: fixed; top: 66px; right: 24px; width: 300px; background: var(--panel); border: 1px solid var(--bd2); border-radius: 12px; box-shadow: var(--sh); z-index: 40; padding: 6px 4px 10px; }
.detail-pop h4 { margin: 8px 13px 0; font-size: 13px; }
.detail-pop .mini { margin: 6px 13px 0; line-height: 1.5; }
.pop-enter-active, .pop-leave-active { transition: all var(--t) ease; }
.pop-enter-from, .pop-leave-to { opacity: 0; transform: translateY(-4px); }
@media (max-width: 1280px) { .shell { grid-template-columns: 172px minmax(0, 1fr) 280px; } .rail { padding: 12px; } }
@media (max-width: 1080px) { .shell { grid-template-columns: 172px minmax(0, 1fr); } .rail { display: none; } }
</style>
