<script setup lang="ts">
import { computed } from 'vue'
import { useDevice } from '../stores/device'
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

const liveIds = computed(() => {
  // Prefer the sealed motor channel (ch01: target/actual position+speed, output, PID error)
  // when the device is reporting it; otherwise fall back to whatever arrives.
  const motor = dev.telemetryMeta.find((c) => c.ch === 1)
  if (motor) {
    const ids = motor.series.map((s) => s.id)
    if (motor.error) ids.push(motor.error.id)
    const seen = ids.filter((id) => dev.channels.includes(id))
    if (seen.length) return seen
  }
  const coil = dev.params.filter((p) => /POS|SPD|TGT/i.test(p.id)).map((p) => p.id)
  const seen = coil.filter((id) => dev.channels.includes(id))
  return seen.length ? seen : dev.channels
})

const readouts = computed(() =>
  dev.params
    .filter((p) => /_(KP|KI|KD)$/.test(p.id))
    .slice(0, 6)
    .map((p) => ({ id: p.id, name: p.displayName, value: dev.values[p.id] ?? p.default })),
)
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>电机 PID</h1>
        <p>位置环 / 速度环在线调参：单项下发后回读校验；整组下发按参数表顺序逐项进行，遇错即停。</p>
      </div>
      <div class="gains">
        <span v-for="r in readouts" :key="r.id" class="gain">
          <span class="k">{{ r.name }}</span>
          <span class="v mono">{{ r.value }}</span>
        </span>
      </div>
    </header>

    <LiveChart title="调试曲线" :ids="liveIds" :height="280" />

    <div class="grid">
      <GroupPanel
        v-for="p in panels"
        :key="p.group"
        :title="p.group"
        :group="p.group"
        :items="p.items"
        :note="`共 ${p.items.length} 项，组内下发成功后版本号 +1`"
      />
      <p v-if="!panels.length" class="empty">参数表里没有位置环/速度环分组。</p>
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
.grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(420px, 1fr)); gap: 16px; align-items: start; }
.mono { font-family: var(--mono); }
.empty { color: var(--tx3); font-size: 13px; }
</style>
