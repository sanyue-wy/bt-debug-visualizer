<script setup lang="ts">
/** A parameter group with per-item download and whole-group download (R25, AC-13/AC-14).
 *
 *  Group download sends reusable writable members in table order, excluding pulse commands.
 *  It stops at the first failure and never resends a succeeded item; only a fully accepted +
 *  readback-matching group bumps the version. Readback is not proof of board application.
 */
import { computed, reactive, watch } from 'vue'
import { useDevice } from '../stores/device'
import type { ParamMeta } from '../types/protocol'
import { fmtValue } from '../utils/params'
import { isTriggerParam } from '../utils/command-safety'
import ParamRow from './ParamRow.vue'

const props = defineProps<{
  title: string
  group: string
  items: ParamMeta[]
  note?: string
  collapsible?: boolean
}>()

const dev = useDevice()
const drafts = reactive<Record<string, number | null>>({})
const edited = reactive<Record<string, boolean>>({})

function onEdit(id: string, v: number | null) {
  drafts[id] = v
  edited[id] = true
}

function deviceOf(id: string): number | null {
  const v = dev.values[id]
  return v == null ? null : v
}

function reset(id: string, force = false) {
  const v = deviceOf(id)
  if (force || drafts[id] === undefined) {
    drafts[id] = v ?? dev.param(id)?.default ?? null
    edited[id] = false
  }
}

for (const p of props.items) reset(p.id, true)

watch(
  () => props.items.map((p) => `${p.id}:${dev.values[p.id] ?? ''}`).join('|'),
  () => {
    for (const p of props.items) {
      const dirty = isDirty(p)
      if (!dirty) reset(p.id, true)
    }
  },
)

function isDirty(p: ParamMeta): boolean {
  if (!edited[p.id]) return false
  const d = drafts[p.id]
  const v = deviceOf(p.id)
  if (d == null || v == null) return false
  return Math.abs(d - v) > Math.max(1e-9, p.step / 1000)
}

// Pulse commands must remain explicit single writes, never members of a download.
const writable = computed(() => props.items.filter((p) => p.access === 'rw' && !isTriggerParam(p.id)))
const dirtyIds = computed(() => writable.value.filter((p) => isDirty(p)).map((p) => p.id))
const busyGroup = computed(() => dev.busy === `group:${props.group}`)
const mismatch = computed(() => dev.status?.versionMismatch ?? false)
const tooBig = computed(() => writable.value.length > (dev.perf?.batchLimit ?? 16))
const canSendGroup = computed(
  () => dev.connected && dirtyIds.value.length > 0 && !mismatch.value && !tooBig.value && !dev.busy,
)

function sendOne(p: ParamMeta) {
  const v = drafts[p.id]
  if (v == null) return
  void dev.writeParam(p.id, v)
}

async function sendGroup() {
  if (!dirtyIds.value.length) return
  const lines = [
    { label: '参数集', value: `${dev.pset?.name ?? '—'} v${dev.pset?.version ?? '—'}` },
    ...dirtyIds.value.map((id) => {
      const meta = dev.param(id)
      return {
        label: meta?.displayName ?? id,
        value: `${fmtValue(deviceOf(id), meta)} → ${fmtValue(drafts[id], meta)}${meta?.unit ? ` ${meta.unit}` : ''}`,
      }
    }),
  ]
  const ok = await dev.askConfirm({ title: `整组下发 · ${props.group}`, lines, okText: '确认下发', danger: false })
  if (!ok) return
  const values: Record<string, number> = {}
  for (const p of writable.value) {
    const v = drafts[p.id] ?? deviceOf(p.id) ?? p.default
    if (v != null) values[p.id] = v
  }
  const out = await dev.writeGroup(props.group, values)
  if (!out) return
  for (const p of writable.value) {
    if (out.partial && out.stoppedAt === p.id) break
    if (!out.partial) reset(p.id, true)
  }
}

const lastResult = computed(() => {
  const b = dev.lastBatch
  if (!b || b.group !== props.group) return null
  return b
})
</script>

<template>
  <section class="panel">
    <header class="head">
      <div>
        <h3>{{ title }}</h3>
        <p v-if="note" class="note">{{ note }}</p>
      </div>
      <div class="actions">
        <span class="count">{{ items.length }} 项</span>
        <span v-if="dirtyIds.length" class="dirty">{{ dirtyIds.length }} 项待下发</span>
        <button class="btn primary" :disabled="!canSendGroup" :title="mismatch ? '参数集版本不一致，请先在「参数集与版本」处理差异' : ''" @click="sendGroup">
          {{ busyGroup ? '下发中…' : '整组下发' }}
        </button>
      </div>
    </header>

    <div v-if="mismatch" class="warn">
      设备参数集版本与本地不一致，整组下发已锁定。
      <router-link to="/paramsets">前往处理回读差异</router-link>
    </div>
    <div v-else-if="tooBig" class="warn">
      本组 {{ writable.length }} 项超过单次批量上限 {{ dev.perf?.batchLimit ?? 16 }}，请分批下发。
    </div>

    <div v-if="lastResult" class="batch" :class="lastResult.partial ? 'part' : 'ok'">
      <span>
        {{ lastResult.partial ? '部分写入' : '整组回读一致' }}：{{ lastResult.applied }} 成功 / {{ lastResult.failed }} 失败
        <template v-if="lastResult.partial && lastResult.stoppedAt">，停在 <code>{{ lastResult.stoppedAt }}</code>，成功项未重发</template>
        <template v-if="lastResult.versionBumped">，版本 → {{ lastResult.psetVersion }}</template>
        <template v-else>，版本号不变（仅整组全成功才 +1）</template>
      </span>
      <span class="elapsed">{{ lastResult.elapsedMs }} ms</span>
    </div>

    <div class="rows">
      <ParamRow
        v-for="p in items"
        :key="p.id"
        :model-value="drafts[p.id]"
        :param="p"
        :device-value="deviceOf(p.id)"
        :illegal="dev.illegal.has(p.id)"
        :busy="!!dev.busy"
        @update:model-value="onEdit(p.id, $event)"
        @send="sendOne(p)"
      />
    </div>
  </section>
</template>

<style scoped>
.panel { background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); overflow: hidden; }
.head { display: flex; align-items: flex-start; justify-content: space-between; gap: 12px; padding: 14px 16px; border-bottom: 1px solid var(--bd); background: var(--panel2); }
h3 { margin: 0; font-size: 14px; font-weight: 650; color: var(--tx); }
.note { margin: 2px 0 0; font-size: 12px; color: var(--tx3); }
.actions { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
.count { font-size: 12px; color: var(--tx3); }
.dirty { font-size: 12px; color: var(--warn-tx); }
.btn { padding: 5px 12px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 12px; cursor: pointer; }
.btn.primary { border-color: var(--ac); background: var(--ac-tint); color: var(--ac-tx); font-weight: 600; }
.btn.primary:hover:not(:disabled) { background: var(--ac); color: var(--ac-on); }
.btn:disabled { opacity: .45; cursor: default; }
.warn { padding: 9px 16px; font-size: 12px; color: var(--warn-tx); background: color-mix(in srgb, var(--warn) 12%, transparent); border-bottom: 1px solid var(--bd); }
.warn a { color: var(--ac-tx); margin-left: 6px; }
.batch { display: flex; justify-content: space-between; gap: 10px; padding: 8px 16px; font-size: 12px; border-bottom: 1px solid var(--bd); }
.batch.ok { color: var(--ok-tx); background: color-mix(in srgb, var(--ok) 10%, transparent); }
.batch.part { color: var(--warn-tx); background: color-mix(in srgb, var(--warn) 12%, transparent); }
.batch code { font-family: var(--mono); }
.elapsed { font-family: var(--mono); color: var(--tx3); }
.rows { display: block; }
</style>
