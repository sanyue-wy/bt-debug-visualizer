<script setup lang="ts">
/** Parameter set, first-time creation, readback diff and version rules (T6, AC-11/12/17/18). */
import { computed, ref, watch } from 'vue'
import { useDevice } from '../stores/device'
import type { DiffEntry } from '../types/protocol'
import { fmtTime, fmtValue } from '../utils/params'
import { isTriggerParam } from '../utils/command-safety'

const dev = useDevice()
const newName = ref('')
const renameTo = ref('')
const showSame = ref(false)

const ps = computed(() => dev.status?.pset ?? null)
const needsCreate = computed(() => dev.status?.needsCreate ?? false)
const mismatch = computed(() => dev.status?.versionMismatch ?? false)

const defaultName = computed(() => {
  const model = dev.table?.model ?? '设备'
  const uid = dev.uid ? dev.uid.slice(-4) : 'new'
  return `${model}-${uid}`
})

watch(
  ps,
  (v) => {
    renameTo.value = v?.name ?? ''
    if (!newName.value) newName.value = defaultName.value
  },
  { immediate: true },
)

const diff = computed(() => dev.diff)
const rows = computed<DiffEntry[]>(() => {
  const all = diff.value?.entries ?? []
  return showSame.value ? all : all.filter((e) => e.kind !== 'same')
})
const sameCount = computed(() => diff.value?.entries.filter((e) => e.kind === 'same').length ?? 0)

const localChanged = computed(() => {
  const map: Record<string, number> = {}
  for (const e of diff.value?.entries ?? []) {
    if (!isTriggerParam(e.paramId) && (e.kind === 'changed' || e.kind === 'only_local') && e.local != null) map[e.paramId] = e.local
  }
  return map
})
const adoptable = computed(() =>
  (diff.value?.entries ?? [])
    .filter((e) => (e.kind === 'changed' || e.kind === 'only_device') && e.device != null)
    .map((e) => e.paramId),
)
const allDiffIds = computed(() => (diff.value?.entries ?? []).filter((e) => e.kind !== 'same').map((e) => e.paramId))
const noDiff = computed(() => !!diff.value && diff.value.changed === 0)
const busyDiff = computed(() => dev.busy === 'diff')

const log = computed(() => [...(ps.value?.changeLog ?? [])].reverse().slice(0, 40))

const RESULT_LABEL: Record<string, string> = {
  applied: '已接收（参数回读一致或触发器 ACK）',
  readback_mismatch: '回读不一致',
  rejected: '被拒绝',
  timeout: '结果未确认（超时，可能已执行）',
  blocked: '校验阻断',
}

function kindLabel(k: DiffEntry['kind']): string {
  return k === 'changed' ? '两边不同' : k === 'only_local' ? '仅本地' : k === 'only_device' ? '仅设备' : '一致'
}

function nameOf(id: string): string {
  return dev.param(id)?.displayName ?? id
}

function paramOf(id: string) {
  return dev.param(id)
}

function create() {
  const name = newName.value.trim()
  if (!name) {
    dev.toast('err', '请填写参数集名称')
    return
  }
  void dev.createSet(name)
}

function rename() {
  const name = renameTo.value.trim()
  if (!name || name === ps.value?.name) return
  void dev.renameSet(name)
}

function applyAllLocal() {
  if (!Object.keys(localChanged.value).length) return
  void dev.applyDiff(localChanged.value)
}

function adoptAllDevice() {
  if (!adoptable.value.length) return
  void dev.adopt(adoptable.value)
}

function resetLocal() {
  void dev.resetLocal()
}
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>参数集与版本</h1>
        <p>设备键 = 用户名称 + 固件 UID；版本只由「整组全成功」推进。设备与本地版本不一致时锁定整组下发，先处理回读差异。</p>
      </div>
    </header>

    <section v-if="needsCreate" class="panel create">
      <header class="ph"><h3>首次建集</h3><span class="mini">从参数表默认值生成 · 版本 v1</span></header>
      <div class="body">
        <p class="hint">
          设备 {{ dev.uid || 'UID 未上报' }} 在本机还没有参数集。新建后会把参数表默认值写入本地归档；设备当前值可用「读取全部 + 回读差异」对比。
        </p>
        <div class="row">
          <input v-model="newName" class="inp" placeholder="参数集名称" />
          <button class="btn primary" @click="create">新建参数集</button>
        </div>
      </div>
    </section>

    <div v-else-if="ps" class="top">
      <section class="panel">
        <header class="ph"><h3>当前参数集</h3><span class="mini mono">{{ ps.uid }}</span></header>
        <div class="body">
          <div class="row">
            <input v-model="renameTo" class="inp" />
            <button class="btn" :disabled="renameTo.trim() === ps.name || !renameTo.trim()" @click="rename">重命名</button>
          </div>
          <div class="chips">
            <span class="tag">本地 v{{ ps.version }}</span>
            <span class="tag" :class="{ bad: mismatch }">设备 v{{ dev.status?.devicePsetVersion || '—' }}</span>
            <span class="tag">{{ ps.business.join(' + ') || dev.table?.businessType }}</span>
            <span class="tag">{{ Object.keys(ps.values).length }} 项值</span>
          </div>
          <p class="hint">
            版本规则：整组下发全部生效且回读一致 → +1；单项/部分生效 → 版本不变，仅记变更。恢复出厂只改本地，不动设备。
          </p>
        </div>
      </section>

      <section class="panel">
        <header class="ph"><h3>版本对齐</h3><span class="mini">T6 规则 5</span></header>
        <div class="body">
          <p class="hint" :class="{ warn: mismatch }">
            <template v-if="mismatch">设备版本（v{{ dev.status?.devicePsetVersion }}）与本地（v{{ ps.version }}）不同，整组下发已锁定。</template>
            <template v-else-if="noDiff">回读一致，版本已对齐。</template>
            <template v-else>先回读并采用设备值，差异清零后才能对齐版本。</template>
          </p>
          <div class="row">
            <button class="btn" :disabled="!noDiff || !mismatch || busyDiff" @click="dev.reconcile()">对齐本地版本到设备</button>
            <button class="btn danger-ghost" @click="resetLocal">恢复出厂（仅本地）</button>
          </div>
          <p class="hint">恢复出厂：本地参数集回默认值、版本重置为 1；设备参数不变（AC-18）。</p>
        </div>
      </section>
    </div>

    <section class="panel">
      <header class="ph">
        <h3>回读差异</h3>
        <div class="ph-actions">
          <label class="chk"><input v-model="showSame" type="checkbox" /> 显示一致项（{{ sameCount }}）</label>
          <button class="btn" :disabled="busyDiff || !dev.connected" @click="dev.diffNow()">
            {{ busyDiff ? '回读中…' : '重新回读' }}
          </button>
        </div>
      </header>

      <div v-if="!diff" class="body">
        <p class="hint">尚未回读。点击「重新回读」从设备逐项读取并与本地参数集比较，默认不写设备（AC-12）。</p>
      </div>

      <template v-else>
        <div class="diff-summary">
          <span>本地 v{{ diff.version }}</span>
          <span>设备 v{{ diff.deviceVersion || '—' }}</span>
          <span :class="{ bad: diff.changed > 0 }">差异 {{ diff.changed }} 项</span>
          <span v-if="diff.illegal.length" class="bad">非法 {{ diff.illegal.length }} 项</span>
        </div>

        <table class="tbl">
          <thead>
            <tr>
              <th>参数</th><th>本地</th><th>设备</th><th>类型</th><th class="act">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="e in rows" :key="e.paramId" :class="e.kind">
              <td>
                <div class="pname">{{ nameOf(e.paramId) }}</div>
                <div class="pid mono">{{ e.paramId }}</div>
              </td>
              <td class="mono">{{ fmtValue(e.local, paramOf(e.paramId)) }}</td>
              <td class="mono">{{ fmtValue(e.device, paramOf(e.paramId)) }}</td>
              <td><span class="kind" :class="e.kind">{{ kindLabel(e.kind) }}</span></td>
              <td class="act">
                <button
                  v-if="(e.kind === 'changed' || e.kind === 'only_device') && e.device != null"
                  class="mini-btn"
                  @click="dev.adopt([e.paramId])"
                >采用设备</button>
                <button
                  v-if="(e.kind === 'changed' || e.kind === 'only_local') && e.local != null"
                  class="mini-btn primary"
                  @click="dev.applyDiff({ [e.paramId]: e.local })"
                >下发本地</button>
              </td>
            </tr>
            <tr v-if="!rows.length">
              <td colspan="5" class="empty">没有差异{{ showSame ? '' : '（可勾选显示一致项）' }}</td>
            </tr>
          </tbody>
        </table>

        <footer class="diff-foot">
          <button class="btn" :disabled="!adoptable.length" @click="adoptAllDevice">全部采用设备值（{{ adoptable.length }}）</button>
          <button class="btn primary" :disabled="!Object.keys(localChanged).length || mismatch" @click="applyAllLocal">
            下发全部本地值（{{ Object.keys(localChanged).length }}）
          </button>
          <span v-if="mismatch" class="mini warn">版本不一致时禁止整组下发</span>
        </footer>
      </template>
    </section>

    <section v-if="ps" class="panel">
      <header class="ph"><h3>变更记录</h3><span class="mini">最近 {{ log.length }} 条 · 单项与逐项下发都记录</span></header>
      <table class="tbl">
        <thead><tr><th>时间</th><th>参数</th><th>变化</th><th>结果</th><th>码</th><th>批次</th></tr></thead>
        <tbody>
          <tr v-for="(c, i) in log" :key="i">
            <td class="mono">{{ fmtTime(c.atMs) }}</td>
            <td class="mono">{{ c.paramId }}</td>
            <td class="mono">{{ c.oldValue ?? '—' }} → {{ c.newValue }}</td>
            <td><span class="res" :class="c.result">{{ RESULT_LABEL[c.result] ?? c.result }}</span></td>
            <td class="mono">{{ c.code ?? '—' }}</td>
            <td class="mono">{{ c.batch ?? '单项' }}</td>
          </tr>
          <tr v-if="!log.length"><td colspan="6" class="empty">暂无变更</td></tr>
        </tbody>
      </table>
    </section>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.page-h h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; font-size: 12.5px; color: var(--tx3); max-width: 900px; }
.panel { background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); overflow: hidden; }
.ph { display: flex; justify-content: space-between; align-items: center; gap: 12px; padding: 11px 14px; background: var(--panel2); border-bottom: 1px solid var(--bd); }
.ph h3 { margin: 0; font-size: 13px; font-weight: 650; }
.ph-actions { display: flex; align-items: center; gap: 12px; }
.mini { font-size: 11px; color: var(--tx3); }
.mini.warn { color: var(--warn-tx); }
.body { padding: 14px; display: flex; flex-direction: column; gap: 10px; }
.row { display: flex; gap: 8px; align-items: center; }
.inp { flex: 1; max-width: 360px; padding: 7px 10px; border: 1px solid var(--bd2); border-radius: 7px; background: var(--panel); color: var(--tx); font-size: 13px; }
.inp:focus { outline: 2px solid var(--ac); outline-offset: -1px; }
.btn { padding: 6px 12px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 12px; cursor: pointer; white-space: nowrap; }
.btn:hover:not(:disabled) { border-color: var(--ac); color: var(--ac-tx); }
.btn:disabled { opacity: .45; cursor: default; }
.btn.primary { border-color: var(--ac); background: var(--ac-tint); color: var(--ac-tx); font-weight: 600; }
.btn.danger-ghost { border-color: var(--err); color: var(--err-tx); background: transparent; }
.chips { display: flex; gap: 6px; flex-wrap: wrap; }
.tag { padding: 2px 9px; border-radius: 999px; background: var(--panel2); border: 1px solid var(--bd); font-size: 11px; color: var(--tx2); }
.tag.bad { border-color: var(--err); color: var(--err-tx); }
.hint { margin: 0; font-size: 12px; color: var(--tx3); line-height: 1.6; }
.hint.warn { color: var(--warn-tx); }
.top { display: grid; grid-template-columns: 1.3fr 1fr; gap: 16px; align-items: start; }
.diff-summary { display: flex; gap: 16px; padding: 9px 14px; font-size: 12px; color: var(--tx2); border-bottom: 1px solid var(--bd); background: var(--panel); }
.diff-summary .bad { color: var(--err-tx); }
.tbl { width: 100%; border-collapse: collapse; font-size: 12px; }
.tbl th { text-align: left; padding: 8px 12px; color: var(--tx3); font-weight: 500; border-bottom: 1px solid var(--bd); background: var(--panel); }
.tbl td { padding: 8px 12px; border-bottom: 1px solid var(--bd); color: var(--tx2); vertical-align: middle; }
.tbl tr.only_device { background: color-mix(in srgb, var(--warn) 7%, transparent); }
.tbl tr.changed { background: color-mix(in srgb, var(--ac) 6%, transparent); }
.tbl tr.only_local { background: color-mix(in srgb, var(--err) 5%, transparent); }
.pname { color: var(--tx); font-size: 12.5px; }
.pid { color: var(--tx3); font-size: 10.5px; }
.act { text-align: right; }
.mono { font-family: var(--mono); font-size: 11.5px; }
.kind { padding: 1px 7px; border-radius: 999px; font-size: 10.5px; background: var(--panel2); border: 1px solid var(--bd); color: var(--tx3); }
.kind.changed { border-color: var(--ac); color: var(--ac-tx); }
.kind.only_device { border-color: var(--warn); color: var(--warn-tx); }
.kind.only_local { border-color: var(--err); color: var(--err-tx); }
.mini-btn { padding: 3px 9px; margin-left: 6px; border-radius: 6px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 11px; cursor: pointer; }
.mini-btn.primary { border-color: var(--ac); color: var(--ac-tx); background: var(--ac-tint); }
.mini-btn:hover { filter: brightness(.98); }
.diff-foot { display: flex; gap: 10px; align-items: center; padding: 12px 14px; border-top: 1px solid var(--bd); background: var(--panel2); flex-wrap: wrap; }
.res { padding: 1px 7px; border-radius: 999px; font-size: 10.5px; background: var(--panel2); color: var(--tx2); }
.res.applied { background: color-mix(in srgb, var(--ok) 14%, transparent); color: var(--ok-tx); }
.res.rejected, .res.blocked { background: color-mix(in srgb, var(--err) 12%, transparent); color: var(--err-tx); }
.res.timeout, .res.readback_mismatch { background: color-mix(in srgb, var(--warn) 16%, transparent); color: var(--warn-tx); }
.chk { display: inline-flex; align-items: center; gap: 5px; font-size: 11.5px; color: var(--tx3); cursor: pointer; }
.empty { color: var(--tx3); text-align: center; padding: 18px; }
@media (max-width: 1180px) { .top { grid-template-columns: 1fr; } }
</style>
