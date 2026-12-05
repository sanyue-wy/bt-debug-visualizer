<script setup lang="ts">
/** Multi-channel live chart bound to the store's telemetry series. */
import { computed, onBeforeUnmount, ref, shallowRef, watch } from 'vue'
import { useDevice } from '../stores/device'
import { PALETTE } from '../utils/params'
import LineChart, { type ChartSeries } from './LineChart.vue'

const props = withDefaults(
  defineProps<{
    title?: string
    ids?: string[]
    match?: RegExp | null
    max?: number
    height?: number
  }>(),
  { title: '', ids: () => [], match: null, max: 4, height: 250 },
)

const dev = useDevice()
const selected = ref<string[]>([])

const available = computed(() => {
  const known = props.ids.length ? props.ids : dev.channels
  const list = props.match ? known.filter((id) => props.match!.test(id)) : known
  // Always return a fresh array: the underlying series list mutates in place, and a same-reference
  // computed would not re-trigger watchers when new channels start arriving.
  return [...list]
})

const active = computed(() => (selected.value.length ? selected.value : available.value.slice(0, props.max)))

watch(
  available,
  (list) => {
    if (!selected.value.length && list.length) selected.value = list.slice(0, props.max)
    selected.value = selected.value.filter((id) => list.includes(id))
  },
  { immediate: true },
)

function toggle(id: string) {
  if (!selected.value.length) selected.value = [...active.value]
  if (selected.value.includes(id)) {
    if (selected.value.length > 1) selected.value = selected.value.filter((x) => x !== id)
  } else if (selected.value.length < 6) {
    selected.value = [...selected.value, id]
  }
}

const times = computed(() => {
  const first = active.value[0]
  return first ? (dev.series[first]?.t ?? []) : []
})

const chartSeries = computed<ChartSeries[]>(() =>
  active.value.map((id, i) => {
    const s = dev.series[id]
    const label = dev.channelLabel(id)
    const n = times.value.length
    const values = new Array<number | null>(n).fill(null)
    if (s) for (let k = 0; k < Math.min(n, s.v.length); k++) values[k] = s.v[k]
    return {
      label,
      color: PALETTE[i % PALETTE.length],
      values,
      illegal: s?.illegal.slice(0, n),
    }
  }),
)

/** Telemetry can arrive faster than useful redraws, so cap chart updates at about 12.5 Hz. */
const paintTimes = shallowRef<number[]>([])
const paintSeries = shallowRef<ChartSeries[]>([])
const PAINT_INTERVAL_MS = 80
let paintTimer: number | null = null
let paintFrame: number | null = null
function schedulePaint() {
  if (paintTimer !== null) return
  paintTimer = window.setTimeout(() => {
    paintTimer = null
    paintFrame = window.requestAnimationFrame(() => {
      paintFrame = null
      paintTimes.value = times.value
      paintSeries.value = chartSeries.value
    })
  }, PAINT_INTERVAL_MS)
}
watch(() => times.value.length, schedulePaint)
watch(active, schedulePaint, { deep: true })
onBeforeUnmount(() => {
  if (paintTimer !== null) window.clearTimeout(paintTimer)
  if (paintFrame !== null) window.cancelAnimationFrame(paintFrame)
})

function lastValue(id: string): string {
  const s = dev.series[id]
  if (!s || !s.v.length) return '—'
  const v = s.v[s.v.length - 1]
  return Number.isInteger(v) ? String(v) : v.toFixed(2)
}
</script>

<template>
  <section class="live">
    <header>
      <div class="ttl">
        <slot name="title"><h3>{{ title || '实时曲线' }}</h3></slot>
        <span class="rate">{{ dev.reportHz || '—' }} Hz · 非法点以红色标出</span>
      </div>
      <div class="chips">
        <button
          v-for="id in available"
          :key="id"
          class="chip"
          :class="{ on: active.includes(id) }"
          :disabled="!active.includes(id) && active.length >= 6"
          @click="toggle(id)"
        >
          {{ dev.channelLabel(id) }}
          <span class="v mono">{{ lastValue(id) }}</span>
        </button>
      </div>
    </header>
    <LineChart
      :times="paintTimes"
      :series="paintSeries"
      :height="height"
      :max-points="dev.downsample ? 1200 : 100000"
      empty-text="设备尚未上报遥测数据"
    />
  </section>
</template>

<style scoped>
.live { background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); padding: 14px 16px 10px; }
header { display: flex; flex-wrap: wrap; gap: 10px; align-items: flex-start; justify-content: space-between; margin-bottom: 8px; }
.ttl h3 { margin: 0; font-size: 14px; font-weight: 650; }
.rate { font-size: 11px; color: var(--tx3); }
.chips { display: flex; flex-wrap: wrap; gap: 6px; }
.chip { display: inline-flex; gap: 6px; align-items: center; padding: 3px 9px; border-radius: 999px; border: 1px solid var(--bd2); background: var(--panel2); color: var(--tx3); font-size: 11.5px; cursor: pointer; }
.chip.on { border-color: var(--ac); background: var(--ac-tint); color: var(--ac-tx); }
.chip:disabled { opacity: .5; cursor: default; }
.v { font-size: 10.5px; opacity: .8; }
.mono { font-family: var(--mono); }
</style>
