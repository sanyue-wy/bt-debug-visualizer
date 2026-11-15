<script setup lang="ts">
import { computed, ref } from 'vue'
import { useDevice } from '../stores/device'
import GroupPanel from '../components/GroupPanel.vue'
import LiveChart from '../components/LiveChart.vue'
import { itemsOf, matchGroups } from '../utils/params'

const dev = useDevice()
const mask = ref({ x: true, y: true, z: true })

const panels = computed(() =>
  matchGroups(dev.params, /陀螺|GYRO/i)
    .map((g) => ({ group: g, items: itemsOf(dev.params, g) }))
    .filter((p) => p.items.length),
)

const maskValue = computed(() => (mask.value.x ? 1 : 0) | (mask.value.y ? 2 : 0) | (mask.value.z ? 4 : 0))

const biases = computed(() =>
  dev.params.filter((p) => /BIAS/i.test(p.id)).map((p) => ({ id: p.id, name: p.displayName, v: dev.values[p.id] ?? p.default })),
)

const canCalib = computed(() => dev.connected && maskValue.value !== 0 && dev.calib.phase !== 'running')

const calibText = computed(() => {
  switch (dev.calib.phase) {
    case 'running': return '校准中，等待设备完成帧（最长 10 s）…'
    case 'done': return `已完成（掩码 ${dev.calib.mask ?? maskValue.value}）`
    case 'timeout': return '超时或失败，请检查固件是否上报 0x43'
    default: return '未执行'
  }
})

function runCalib() {
  void dev.calibrate(maskValue.value)
}
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>陀螺仪</h1>
        <p>零偏、滤波与安装参数。零偏校准为动作类命令：不重试，完成结果由设备 0x43 主动上报。</p>
      </div>
    </header>

    <div class="top">
      <section class="panel calib">
        <header class="ph"><h3>零偏校准</h3><span class="mini">动作类 · 最长 10 s</span></header>
        <div class="body">
          <label class="chk"><input v-model="mask.x" type="checkbox" /> X 轴</label>
          <label class="chk"><input v-model="mask.y" type="checkbox" /> Y 轴</label>
          <label class="chk"><input v-model="mask.z" type="checkbox" /> Z 轴</label>
          <span class="mask mono">mask = {{ maskValue }}</span>
          <button class="btn primary" :disabled="!canCalib" @click="runCalib">
            {{ dev.calib.phase === 'running' ? '校准中…' : '开始校准' }}
          </button>
        </div>
        <div class="state" :class="dev.calib.phase">{{ calibText }}</div>
        <div class="biases">
          <div v-for="b in biases" :key="b.id" class="bias">
            <span class="k">{{ b.name }}</span>
            <span class="v mono">{{ b.v }}</span>
          </div>
        </div>
      </section>

      <LiveChart title="陀螺仪曲线" :match="/GYRO|gyro|WX|WY|WZ|wx|wy|wz/" :height="250" />
    </div>

    <GroupPanel
      v-for="p in panels"
      :key="p.group"
      :title="`${p.group}· 参数`"
      :group="p.group"
      :items="p.items"
      note="标定类参数属「可持久化」，改完可到「整车」页保存到 Flash（R10）"
    />
    <p v-if="!panels.length" class="empty">参数表里没有陀螺仪分组。</p>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.page-h h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; font-size: 12.5px; color: var(--tx3); }
.top { display: grid; grid-template-columns: 360px minmax(0, 1fr); gap: 16px; align-items: start; }
.panel { background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); }
.ph { display: flex; justify-content: space-between; align-items: baseline; padding: 11px 14px; background: var(--panel2); border-bottom: 1px solid var(--bd); border-radius: var(--radius) var(--radius) 0 0; }
.ph h3 { margin: 0; font-size: 13px; font-weight: 650; }
.mini { font-size: 11px; color: var(--tx3); }
.body { display: flex; flex-wrap: wrap; align-items: center; gap: 12px; padding: 14px; font-size: 12.5px; color: var(--tx2); }
.chk { display: inline-flex; gap: 5px; align-items: center; cursor: pointer; }
.mask { color: var(--tx3); font-size: 11px; }
.btn { padding: 6px 13px; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 12px; cursor: pointer; }
.btn.primary { border-color: var(--ac); background: var(--ac-tint); color: var(--ac-tx); font-weight: 600; }
.btn.primary:hover:not(:disabled) { background: var(--ac); color: var(--ac-on); }
.btn:disabled { opacity: .45; cursor: default; }
.state { padding: 0 14px 12px; font-size: 12px; color: var(--tx3); }
.state.running { color: var(--warn-tx); }
.state.done { color: var(--ok-tx); }
.state.timeout { color: var(--err-tx); }
.biases { display: flex; gap: 10px; flex-wrap: wrap; padding: 0 14px 14px; }
.bias { flex: 1; min-width: 84px; border: 1px solid var(--bd); border-radius: 8px; padding: 7px 9px; background: var(--panel2); }
.bias .k { display: block; font-size: 10.5px; color: var(--tx3); }
.bias .v { font-size: 13px; }
.mono { font-family: var(--mono); }
.empty { color: var(--tx3); font-size: 13px; }
@media (max-width: 1180px) { .top { grid-template-columns: 1fr; } }
</style>
