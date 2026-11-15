<script setup lang="ts">
/** Live telemetry chart (uPlot + self-written LTTB, R23).
 *
 *  Upstream values flagged "非法" keep their raw value and are drawn in the error colour on
 *  top of the normal trace (AC-01). Down-sampling keeps at most `maxPoints` x-positions.
 */
import { computed, onBeforeUnmount, onMounted, ref, shallowRef, watch } from 'vue'
import uPlot from 'uplot'
import 'uplot/dist/uPlot.min.css'
import { lttbIndices } from '../utils/lttb'

export interface ChartSeries {
  label: string
  color: string
  values: (number | null)[]
  illegal?: boolean[]
}

const props = withDefaults(
  defineProps<{
    times: number[]
    series: ChartSeries[]
    height?: number
    maxPoints?: number
    yRange?: [number, number] | null
    emptyText?: string
  }>(),
  { height: 240, maxPoints: 1200, yRange: null, emptyText: '等待设备遥测…' },
)

const host = ref<HTMLDivElement>()
const current = shallowRef<{ times: number[]; series: ChartSeries[] }>({ times: [], series: [] })
let chart: uPlot | null = null
let errColor = '#e06666'
let ro: ResizeObserver | null = null
let themeMo: MutationObserver | null = null

const view = computed(() => {
  const n = props.times.length
  const nSeries = props.series.length
  if (!n || !nSeries) {
    return { times: [] as number[], series: props.series.map((s) => ({ ...s, values: [] as (number | null)[], illegal: [] as boolean[] })) }
  }
  let idx: number[] | null = null
  if (n > props.maxPoints) {
    const primary = props.series.find((s) => s.values.length === n) ?? props.series[0]
    idx = lttbIndices(props.times, primary.values, props.maxPoints)
  }
  const pick = <T>(arr: T[]): T[] => (idx ? idx.map((i) => arr[i]) : arr.slice())
  return {
    times: pick(props.times),
    series: props.series.map((s) => ({
      ...s,
      values: pick(s.values),
      illegal: s.illegal ? pick(s.illegal) : [],
    })),
  }
})

const hasData = computed(() => view.value.times.length > 0)

const rebuildKey = computed(() =>
  props.series.map((s) => `${s.label}|${s.color}`).join(';') + `|${props.height}`,
)

function css(name: string, fallback: string): string {
  const v = getComputedStyle(document.documentElement).getPropertyValue(name).trim()
  return v || fallback
}

function fmtAxis(v: number): string {
  if (v === 0) return '0'
  if (Number.isInteger(v)) return String(v)
  const a = Math.abs(v)
  if (a >= 100) return v.toFixed(0)
  if (a >= 1) return v.toFixed(2)
  return v.toFixed(3)
}

function drawIllegal(u: uPlot) {
  const data = current.value
  const ctx = u.ctx
  const { left, top, width, height } = u.bbox
  ctx.save()
  ctx.beginPath()
  ctx.rect(left, top, width, height)
  ctx.clip()
  ctx.strokeStyle = errColor
  ctx.fillStyle = errColor
  ctx.lineWidth = Math.max(1.5, uPlot.pxRatio * 1.5)

  for (let si = 0; si < data.series.length; si++) {
    const mask = data.series[si].illegal
    if (!mask || !mask.some(Boolean)) continue
    const ys = (u.data[si + 1] ?? []) as (number | null)[]
    let run: [number, number][] = []
    const flush = () => {
      if (!run.length) return
      if (run.length === 1) {
        const [x, y] = run[0]
        ctx.beginPath()
        ctx.arc(x, y, Math.max(2, uPlot.pxRatio * 2.2), 0, Math.PI * 2)
        ctx.fill()
      } else {
        ctx.beginPath()
        ctx.moveTo(run[0][0], run[0][1])
        for (let k = 1; k < run.length; k++) ctx.lineTo(run[k][0], run[k][1])
        ctx.stroke()
      }
      run = []
    }
    for (let i = 0; i < mask.length; i++) {
      const y = ys[i]
      if (!mask[i] || y == null || !Number.isFinite(y)) {
        flush()
        continue
      }
      run.push([u.valToPos(u.data[0][i], 'x', true), u.valToPos(y, 'y', true)])
    }
    flush()
  }
  ctx.restore()
}

function buildOptions(width: number): uPlot.Options {
  errColor = css('--err', '#e06666')
  const tx3 = css('--tx3', '#5b7480')
  const grid = css('--grid', 'rgba(15,42,51,.05)')
  const bd = css('--bd', '#e4eef0')
  const mono = css('--mono', 'monospace')

  const series: uPlot.Series[] = [
    {},
    ...props.series.map<uPlot.Series>((s) => ({
      label: s.label,
      stroke: s.color,
      width: 2,
      points: { show: false },
      spanGaps: false,
      value: (_u, v) => (v == null ? '—' : fmtAxis(v)),
    })),
  ]

  return {
    width,
    height: props.height,
    padding: [10, 12, 0, 6],
    cursor: {
      drag: { x: true, y: false, setScale: true },
      points: { size: 6, width: 1.5 },
    },
    legend: { show: true, live: true },
    scales: {
      x: { time: false },
      y: { range: props.yRange ? [props.yRange[0], props.yRange[1]] : undefined },
    },
    axes: [
      {
        stroke: tx3,
        font: `11px ${mono}`,
        grid: { stroke: grid, width: 1 },
        ticks: { stroke: bd, width: 1, size: 4 },
        values: (_u, splits) => splits.map((v) => (v >= 1000 ? `${(v / 1000).toFixed(1)}k` : fmtAxis(v))),
      },
      {
        stroke: tx3,
        font: `11px ${mono}`,
        size: 54,
        grid: { stroke: grid, width: 1 },
        ticks: { stroke: bd, width: 1, size: 4 },
        values: (_u, splits) => splits.map(fmtAxis),
      },
    ],
    series,
    hooks: { draw: [drawIllegal] },
  }
}

function dataNow(): uPlot.AlignedData {
  const v = view.value
  return [v.times, ...v.series.map((s) => s.values)] as uPlot.AlignedData
}

function make() {
  if (!host.value) return
  destroy()
  const width = Math.max(320, host.value.clientWidth)
  chart = new uPlot(buildOptions(width), dataNow(), host.value)
}

function destroy() {
  chart?.destroy()
  chart = null
}

watch(view, (v) => {
  current.value = v
  chart?.setData(dataNow(), true)
})

watch(rebuildKey, () => make())

onMounted(() => {
  current.value = view.value
  make()
  ro = new ResizeObserver(() => {
    if (!chart || !host.value) return
    chart.setSize({ width: Math.max(320, host.value.clientWidth), height: props.height })
  })
  if (host.value) ro.observe(host.value)
  themeMo = new MutationObserver(() => make())
  themeMo.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme', 'data-accent'] })
})

onBeforeUnmount(() => {
  ro?.disconnect()
  themeMo?.disconnect()
  destroy()
})
</script>

<template>
  <div class="chart-wrap">
    <div ref="host" class="chart" />
    <div v-if="!hasData" class="empty">{{ emptyText }}</div>
  </div>
</template>

<style scoped>
.chart-wrap { position: relative; width: 100%; }
.chart { width: 100%; }
.empty {
  position: absolute; inset: 0; display: flex; align-items: center; justify-content: center;
  color: var(--tx3); font-size: 13px; pointer-events: none;
}
/* uPlot always renders a legend row for the x series ("Value"); it is not a channel. */
.chart :deep(.u-legend .u-series:first-child) { display: none; }
</style>
