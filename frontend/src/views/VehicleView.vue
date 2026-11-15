<script setup lang="ts">
import { computed } from 'vue'
import { useDevice } from '../stores/device'
import GroupPanel from '../components/GroupPanel.vue'
import { itemsOf, matchGroups } from '../utils/params'

const dev = useDevice()

const panels = computed(() =>
  matchGroups(dev.params, /整车|转向|车体|VEHICLE|YAW/i)
    .map((g) => ({ group: g, items: itemsOf(dev.params, g) }))
    .filter((p) => p.items.length),
)

const persistable = computed(() => dev.params.filter((p) => p.persistence === 'persistable'))
const ram = computed(() => dev.params.filter((p) => p.persistence === 'ram'))
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>整车</h1>
        <p>机械参数、转向参数与 Flash 持久化。只有「掉电保持」类参数会写入设备 Flash，PID 等 RAM 参数不会。</p>
      </div>
      <button class="btn primary" :disabled="!dev.connected" @click="dev.saveFlash()">保存到 Flash</button>
    </header>

    <div class="summary">
      <div class="card">
        <span class="k">掉电保持类</span>
        <strong>{{ persistable.length }}</strong>
        <span class="s">标定 / 机械 / 滤波</span>
      </div>
      <div class="card">
        <span class="k">RAM 类</span>
        <strong>{{ ram.length }}</strong>
        <span class="s">断电回默认（R10）</span>
      </div>
      <div class="card warnish">
        <span class="k">保存范围</span>
        <strong>仅持久化</strong>
        <span class="s">二次确认后下发 0x13</span>
      </div>
    </div>

    <GroupPanel
      v-for="p in panels"
      :key="p.group"
      :title="p.group"
      :group="p.group"
      :items="p.items"
      note="整组下发全部成功且回读一致后，参数集版本 +1"
    />
    <p v-if="!panels.length" class="empty">参数表里没有整车/转向分组。</p>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.page-h { display: flex; justify-content: space-between; align-items: flex-start; gap: 16px; }
h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; font-size: 12.5px; color: var(--tx3); max-width: 720px; }
.btn { padding: 7px 14px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 12px; cursor: pointer; }
.btn.primary { border-color: var(--ac); background: var(--ac-tint); color: var(--ac-tx); font-weight: 600; }
.btn.primary:hover:not(:disabled) { background: var(--ac); color: var(--ac-on); }
.btn:disabled { opacity: .45; cursor: default; }
.summary { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 12px; }
.card { display: flex; flex-direction: column; gap: 2px; padding: 12px 14px; background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); }
.card .k { font-size: 11.5px; color: var(--tx3); }
.card strong { font-size: 19px; font-family: var(--mono); }
.card .s { font-size: 11px; color: var(--tx3); }
.card.warnish { border-left: 3px solid var(--warn); }
.empty { color: var(--tx3); font-size: 13px; }
</style>
