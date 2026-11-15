<script setup lang="ts">
/** One table-driven parameter control (R22): type/range/step/permission all come from the
 *  metadata table; nothing about a specific parameter is hard-coded here. */
import { computed } from 'vue'
import type { ParamMeta } from '../types/protocol'
import { fmtValue } from '../utils/params'

const props = defineProps<{
  param: ParamMeta
  deviceValue: number | null | undefined
  modelValue: number | null
  illegal?: boolean
  busy?: boolean
}>()

const emit = defineEmits<{
  (e: 'update:modelValue', v: number | null): void
  (e: 'send'): void
}>()

const writable = computed(() => props.param.access === 'rw')
const step = computed(() => (props.param.step > 0 ? props.param.step : 0.01))
const range = computed(() => props.param.max - props.param.min)
const useSlider = computed(
  () => writable.value && Number.isFinite(range.value) && range.value > 0 && range.value / step.value <= 5000,
)
const invalid = computed(() => {
  if (props.modelValue == null || !Number.isFinite(props.modelValue)) return true
  const p = props.param
  if (p.dtype === 'bool' || p.dtype === 'enum') {
    return !Number.isInteger(props.modelValue) || props.modelValue < p.min || props.modelValue > p.max
  }
  return props.modelValue < p.min || props.modelValue > p.max
})
const dirty = computed(() => {
  if (props.modelValue == null) return false
  const dev = props.deviceValue
  if (dev == null) return false
  return Math.abs(props.modelValue - dev) > Math.max(1e-9, step.value / 1000)
})
const isInt = computed(() => ['bool', 'enum', 'uint8', 'uint16', 'int32'].includes(props.param.dtype))
const badge = computed(() => (props.param.persistence === 'persistable' ? '掉电保持' : props.param.persistence === 'readonly' ? '只读' : 'RAM'))

function set(v: number | null) {
  emit('update:modelValue', v)
}

function onInput(ev: Event) {
  const raw = (ev.target as HTMLInputElement).value
  if (raw === '') return set(null)
  const v = Number(raw)
  set(Number.isFinite(v) ? v : null)
}

function nudge(dir: 1 | -1) {
  const base = props.modelValue ?? props.deviceValue ?? props.param.default
  let v = base + dir * step.value
  if (isInt.value) v = Math.round(v)
  v = Math.min(props.param.max, Math.max(props.param.min, v))
  set(Number(v.toFixed(6)))
}
</script>

<template>
  <div class="prow" :class="{ dirty, illegal, bad: invalid && dirty }">
    <div class="meta">
      <div class="name">
        <span>{{ param.displayName }}</span>
        <span v-if="illegal" class="tag err">非法</span>
        <span class="tag" :class="param.persistence === 'ram' ? '' : 'subtle'">{{ badge }}</span>
      </div>
      <div class="id" :title="param.description">{{ param.id }} · {{ param.min }} … {{ param.max }}<span v-if="param.unit"> · {{ param.unit }}</span></div>
    </div>

    <div class="ctrl">
      <template v-if="writable">
        <div class="num">
          <button class="step" :disabled="busy" title="减一步" @click="nudge(-1)">−</button>
          <input
            class="inp"
            :class="{ 'is-bad': invalid && dirty }"
            type="number"
            :step="step"
            :min="param.min"
            :max="param.max"
            :value="modelValue ?? ''"
            :disabled="busy"
            @input="onInput"
            @keydown.enter.prevent="dirty && !invalid && emit('send')"
          />
          <button class="step" :disabled="busy" title="加一步" @click="nudge(1)">+</button>
        </div>
        <input
          v-if="useSlider"
          class="slider"
          type="range"
          :min="param.min"
          :max="param.max"
          :step="step"
          :value="modelValue ?? param.min"
          :disabled="busy"
          @input="onInput"
        />
        <div class="foot">
          <span class="dev">设备 {{ fmtValue(deviceValue, param) }}</span>
          <span v-if="dirty" class="dot" title="未下发" />
          <button class="send" :disabled="!dirty || invalid || busy" @click="emit('send')">
            {{ busy ? '下发中…' : '下发' }}
          </button>
        </div>
      </template>
      <div v-else class="ro">
        {{ fmtValue(deviceValue, param) }}<span v-if="param.unit"> {{ param.unit }}</span>
      </div>
    </div>
  </div>
</template>

<style scoped>
.prow { display: grid; grid-template-columns: minmax(0, 1fr) 200px; gap: 16px; padding: 12px 14px; border-bottom: 1px solid var(--bd); align-items: center; }
.prow:last-child { border-bottom: 0; }
.prow.dirty { background: var(--ac-tint); }
.prow.illegal { box-shadow: inset 3px 0 0 var(--err); }
.name { display: flex; align-items: center; gap: 8px; font-weight: 550; color: var(--tx); }
.id { margin-top: 2px; font: 11px/1.5 var(--mono); color: var(--tx3); }
.tag { padding: 1px 6px; border-radius: 999px; font-size: 10px; font-weight: 500; background: var(--panel2); color: var(--tx2); }
.tag.err { background: color-mix(in srgb, var(--err) 16%, transparent); color: var(--err-tx); }
.tag.subtle { background: transparent; border: 1px solid var(--bd2); }
.ctrl { display: flex; flex-direction: column; gap: 6px; }
.num { display: flex; align-items: stretch; }
.step { width: 28px; border: 1px solid var(--bd2); background: var(--panel2); color: var(--tx2); cursor: pointer; }
.step:first-child { border-radius: 7px 0 0 7px; }
.step:last-child { border-radius: 0 7px 7px 0; }
.step:hover:not(:disabled) { background: var(--ac-tint); color: var(--ac-tx); }
.inp { flex: 1; min-width: 0; width: 100%; text-align: center; padding: 5px 6px; border: 1px solid var(--bd2); border-left: 0; border-right: 0; background: var(--panel); color: var(--tx); font: 13px var(--mono); }
.inp:focus { outline: 2px solid var(--ac); outline-offset: -1px; }
.inp.is-bad { color: var(--err-tx); background: color-mix(in srgb, var(--err) 8%, var(--panel)); }
.slider { width: 100%; accent-color: var(--ac); }
.foot { display: flex; align-items: center; gap: 8px; font-size: 11px; color: var(--tx3); }
.dev { font-family: var(--mono); }
.dot { width: 7px; height: 7px; border-radius: 50%; background: var(--warn); }
.send { margin-left: auto; padding: 3px 10px; border-radius: 6px; border: 1px solid var(--ac); background: var(--ac-tint); color: var(--ac-tx); font-size: 12px; cursor: pointer; }
.send:hover:not(:disabled) { background: var(--ac); color: var(--ac-on); }
.send:disabled { opacity: .45; cursor: default; }
.ro { text-align: right; font: 13px var(--mono); color: var(--tx2); }
</style>
