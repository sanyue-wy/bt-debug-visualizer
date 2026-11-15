<script setup lang="ts">
import { computed, ref } from 'vue'
import { useDevice } from '../stores/device'
import type { LogEvent } from '../stores/device'
import { fmtTime } from '../utils/params'
import {
  exportLogs,
  fetchDebugLog,
  listLogFiles,
  saveDebugLog,
  type DebugRecord,
  type LogFileInfo,
} from '../api/http'

const dev = useDevice()
const filter = ref('all')
const search = ref('')
const paused = ref(false)
const frozen = ref<LogEvent[]>([])

const KINDS = [
  { key: 'all', label: '全部' },
  { key: 'transaction', label: '事务' },
  { key: 'batch', label: '整组' },
  { key: 'notice', label: '通知' },
  { key: 'frame', label: '帧' },
  { key: 'frame_error', label: '帧错误' },
  { key: 'link', label: '链路' },
  { key: 'state', label: '状态' },
]

/** Raw frames are 20–100 Hz; they are shown only under the 「帧」 filter so they never drown
 *  transactions and notices. */
function base(): LogEvent[] {
  return filter.value === 'frame' ? dev.frames : dev.events
}

const source = computed(() => (paused.value ? frozen.value : base()))

const list = computed(() => {
  const q = search.value.trim().toLowerCase()
  return source.value.filter((e) => {
    if (filter.value !== 'all') {
      if (filter.value === 'frame' && e.type !== 'frame' && e.type !== 'inject') return false
      else if (filter.value !== 'frame' && e.type !== filter.value) return false
    }
    if (!q) return true
    return (e.text + ' ' + (e.hex ?? '') + ' ' + (e.action ?? '')).toLowerCase().includes(q)
  })
})

function togglePause() {
  if (!paused.value) frozen.value = [...base()]
  paused.value = !paused.value
}

function clear() {
  dev.events.length = 0
  dev.frames.length = 0
  frozen.value = []
}

// --- backend logs (AC-28/29) -------------------------------------------------------------
const backendBusy = ref('')
const logDir = ref('')
const logFiles = ref<LogFileInfo[]>([])
const debugRecords = ref<DebugRecord[]>([])
const debugTotal = ref(0)
const debugCapacity = ref(0)
const showDebug = ref(false)

async function withBackend(label: string, fn: () => Promise<void>) {
  backendBusy.value = label
  try {
    await fn()
  } catch (e) {
    dev.toast('err', `${label}失败`, String((e as Error).message ?? e))
  } finally {
    backendBusy.value = ''
  }
}

function refreshFiles() {
  return withBackend('读取日志目录', async () => {
    const r = await listLogFiles()
    logDir.value = r.dir
    logFiles.value = r.files
  })
}

function doExport() {
  return withBackend('导出持久日志', async () => {
    const r = await exportLogs()
    dev.toast('ok', `已导出 ${r.files} 个日志文件`, r.path)
    await refreshFiles()
  })
}

function doSaveDebug() {
  return withBackend('保存调试日志', async () => {
    const r = await saveDebugLog()
    dev.toast('ok', '调试日志已另存（nonpersistent）', r.path)
    await refreshFiles()
  })
}

function loadDebug() {
  return withBackend('读取调试日志', async () => {
    const r = await fetchDebugLog(200)
    debugRecords.value = r.records
    debugTotal.value = r.total
    debugCapacity.value = r.capacity
    showDebug.value = true
  })
}

function fmtSize(n: number) {
  if (n < 1024) return `${n} B`
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`
  return `${(n / 1024 / 1024).toFixed(1)} MB`
}
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>日志</h1>
        <p>连接内实时事件（最多保留 600 条）。持久化审计日志在后端 <code>logs/</code> 目录按天滚动。</p>
      </div>
      <div class="acts">
        <button class="btn" @click="togglePause">{{ paused ? '继续' : '暂停' }}</button>
        <button class="btn" @click="clear">清空</button>
      </div>
    </header>

    <section class="panel">
      <div class="bar">
        <div class="kinds">
          <button v-for="k in KINDS" :key="k.key" class="kind" :class="{ on: filter === k.key }" @click="filter = k.key">
            {{ k.label }}
          </button>
        </div>
        <input v-model="search" class="inp" placeholder="搜索参数、错误码、动作…" />
        <span class="mini">{{ list.length }} 条</span>
      </div>

      <table class="tbl">
        <thead>
          <tr><th class="w-time">时间</th><th class="w-type">类型</th><th>内容</th><th class="w-code">码</th><th>建议动作</th></tr>
        </thead>
        <tbody>
          <template v-for="(e, i) in list" :key="i">
            <tr :class="e.type">
              <td class="mono">{{ fmtTime(e.t) }}</td>
              <td><span class="ty">{{ e.type }}</span></td>
              <td class="txt">
                {{ e.text }}
                <div v-if="e.hex" class="hex mono">{{ e.hex }}</div>
                <div v-if="e.action" class="act-line">{{ e.action }}</div>
              </td>
              <td class="mono code">{{ e.code ?? '—' }}</td>
              <td class="act">{{ e.action ?? '' }}</td>
            </tr>
          </template>
          <tr v-if="!list.length"><td colspan="5" class="empty">没有匹配的事件</td></tr>
        </tbody>
      </table>
    </section>

    <section class="panel">
      <div class="bar">
        <strong class="sec-title">后端日志</strong>
        <span class="mini">{{ logDir || '未读取' }}</span>
        <span class="spacer"></span>
        <button class="btn" :disabled="!!backendBusy" @click="refreshFiles">刷新文件</button>
        <button class="btn" :disabled="!!backendBusy" @click="doExport">导出持久日志</button>
        <button class="btn" :disabled="!!backendBusy" @click="doSaveDebug">保存调试日志</button>
        <button class="btn" :disabled="!!backendBusy" @click="loadDebug">查看调试日志</button>
      </div>
      <p class="hint">
        持久日志按天滚动保留 7 天；调试日志只存在内存环里，另存文件名含
        <code>nonpersistent</code>，且不会进入导出包。
      </p>
      <table v-if="logFiles.length" class="tbl">
        <thead><tr><th>文件</th><th class="w-size">大小</th><th class="w-time">修改时间</th></tr></thead>
        <tbody>
          <tr v-for="f in logFiles" :key="f.name">
            <td class="mono">{{ f.name }}</td>
            <td class="mono">{{ fmtSize(f.sizeBytes) }}</td>
            <td class="mono">{{ fmtTime(f.modifiedAtMs) }}</td>
          </tr>
        </tbody>
      </table>
      <table v-if="showDebug" class="tbl debug-tbl">
        <thead>
          <tr>
            <th class="w-time">时间</th><th class="w-level">级别</th><th class="w-target">模块</th><th>内容</th>
          </tr>
        </thead>
        <tbody>
          <tr v-for="(r, i) in debugRecords" :key="i">
            <td class="mono">{{ r.tsText }}</td>
            <td class="mono">{{ r.level }}</td>
            <td class="mono">{{ r.target }}</td>
            <td class="txt">{{ r.message }}</td>
          </tr>
          <tr v-if="!debugRecords.length">
            <td colspan="4" class="empty">调试环为空（{{ debugTotal }}/{{ debugCapacity }}）</td>
          </tr>
        </tbody>
      </table>
    </section>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.sec-title { font-size: 13px; }
.spacer { flex: 1; }
.hint { margin: 0 16px 12px; color: var(--ac-mut); font-size: 12px; line-height: 1.6; }
.hint code { font-family: var(--mono); }
.w-size { width: 90px; }
.w-level { width: 64px; }
.w-target { width: 110px; }
.debug-tbl { max-height: 320px; }
.page-h { display: flex; justify-content: space-between; align-items: flex-start; gap: 16px; }
h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; font-size: 12.5px; color: var(--tx3); }
.page-h code { font-family: var(--mono); font-size: 11.5px; }
.acts { display: flex; gap: 8px; }
.btn { padding: 6px 12px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 12px; cursor: pointer; }
.btn:hover { border-color: var(--ac); color: var(--ac-tx); }
.panel { background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); overflow: hidden; }
.bar { display: flex; gap: 12px; align-items: center; flex-wrap: wrap; padding: 10px 12px; border-bottom: 1px solid var(--bd); background: var(--panel2); }
.kinds { display: flex; gap: 4px; flex-wrap: wrap; }
.kind { padding: 3px 9px; border-radius: 999px; border: 1px solid transparent; background: transparent; color: var(--tx3); font-size: 11.5px; cursor: pointer; }
.kind.on { background: var(--ac-tint); border-color: var(--ac); color: var(--ac-tx); }
.inp { margin-left: auto; width: 260px; padding: 5px 9px; border: 1px solid var(--bd2); border-radius: 7px; background: var(--panel); color: var(--tx); font-size: 12px; }
.mini { font-size: 11px; color: var(--tx3); }
.tbl { width: 100%; border-collapse: collapse; font-size: 12px; }
.tbl th { text-align: left; padding: 8px 12px; color: var(--tx3); font-weight: 500; border-bottom: 1px solid var(--bd); }
.tbl td { padding: 7px 12px; border-bottom: 1px solid var(--bd); color: var(--tx2); vertical-align: top; }
.w-time { width: 108px; } .w-type { width: 88px; } .w-code { width: 62px; }
.mono { font-family: var(--mono); font-size: 11px; }
.ty { padding: 1px 6px; border-radius: 5px; background: var(--panel2); color: var(--tx3); font-size: 10.5px; }
tr.notice td, tr.transaction td { color: var(--tx); }
tr.frame_error td { color: var(--err-tx); }
.code { color: var(--err-tx); }
.txt { line-height: 1.55; }
.hex { margin-top: 3px; color: var(--tx3); overflow-wrap: anywhere; }
.act-line { margin-top: 3px; font-size: 11px; color: var(--warn-tx); }
.empty { text-align: center; color: var(--tx3); padding: 22px; }
</style>
