<script setup lang="ts">
import { computed } from 'vue'
import { useDevice } from '../stores/device'
import LiveChart from '../components/LiveChart.vue'
import { fmtTime } from '../utils/params'

const dev = useDevice()

const stats = computed(() => [
  {
    label: '参数集版本',
    value: dev.pset ? `v${dev.pset.version}` : '未建集',
    sub: dev.status?.devicePsetVersion ? `设备 v${dev.status.devicePsetVersion}` : '设备未上报',
    bad: !!dev.status?.versionMismatch,
  },
  {
    label: '上报频率',
    value: dev.reportHz ? `${dev.reportHz} Hz` : '—',
    sub: dev.connected ? '整帧遥测' : '未连接',
    bad: false,
  },
  {
    label: '非法参数',
    value: String(dev.illegal.size),
    sub: dev.illegal.size ? '已标记放行（AC-01）' : '全部在范围内',
    bad: dev.illegal.size > 0,
  },
  {
    label: '曲线点位',
    value: String(dev.channels.reduce((n, id) => n + (dev.series[id]?.t.length ?? 0), 0)),
    sub: `${dev.channels.length} 个通道`,
    bad: false,
  },
])

const tx = computed(() =>
  dev.events
    .filter((e) => e.type === 'transaction' || e.type === 'batch' || e.type === 'read')
    .slice(0, 12),
)

const illegalList = computed(() => [...dev.illegal])
</script>

<template>
  <div class="page">
    <header class="page-h">
      <div>
        <h1>总览</h1>
        <p>设备身份、参数集状态与实时上行数据。所有数值来自设备回读或遥测，非法值标红后保留原值。</p>
      </div>
      <div class="h-actions">
        <button class="btn" :disabled="!dev.connected" @click="dev.readAll()">读取全部</button>
        <button class="btn" :disabled="!dev.pset" @click="dev.diffNow()">回读差异</button>
      </div>
    </header>

    <div class="stats">
      <div v-for="s in stats" :key="s.label" class="stat" :class="{ bad: s.bad }">
        <span class="label">{{ s.label }}</span>
        <strong>{{ s.value }}</strong>
        <span class="sub">{{ s.sub }}</span>
      </div>
    </div>

    <LiveChart title="实时遥测" :height="300" />

    <div class="cols">
      <section class="panel">
        <header class="ph"><h3>最近事务</h3><span class="mini">下发结果与回读</span></header>
        <table class="tbl">
          <thead><tr><th>时间</th><th>类型</th><th>内容</th><th>码</th></tr></thead>
          <tbody>
            <tr v-for="(e, i) in tx" :key="i">
              <td class="mono">{{ fmtTime(e.t) }}</td>
              <td>{{ e.type === 'transaction' ? '单项' : e.type === 'batch' ? '整组' : '读取' }}</td>
              <td>{{ e.text }}</td>
              <td class="mono">{{ e.code ?? '—' }}</td>
            </tr>
            <tr v-if="!tx.length"><td colspan="4" class="empty">暂无事务</td></tr>
          </tbody>
        </table>
      </section>

      <section class="panel">
        <header class="ph"><h3>非法上行值</h3><span class="mini">AC-01 · 放行并标记</span></header>
        <ul class="ilist">
          <li v-for="id in illegalList" :key="id">
            <span class="mono">{{ id }}</span>
            <span>{{ dev.param(id)?.displayName ?? '' }}</span>
            <span class="mono v">{{ dev.values[id] ?? '—' }}</span>
          </li>
          <li v-if="!illegalList.length" class="empty">没有越界或非法值</li>
        </ul>
      </section>
    </div>
  </div>
</template>

<style scoped>
.page { display: flex; flex-direction: column; gap: 16px; }
.page-h { display: flex; justify-content: space-between; align-items: flex-start; gap: 16px; }
h1 { margin: 0; font-size: 20px; font-weight: 650; }
.page-h p { margin: 4px 0 0; font-size: 12.5px; color: var(--tx3); }
.h-actions { display: flex; gap: 8px; }
.btn { padding: 6px 13px; white-space: nowrap; border-radius: 7px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); font-size: 12px; cursor: pointer; }
.btn:hover:not(:disabled) { border-color: var(--ac); color: var(--ac-tx); }
.btn:disabled { opacity: .45; cursor: default; }
.stats { display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); gap: 12px; }
.stat { background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); padding: 12px 14px; display: flex; flex-direction: column; gap: 2px; }
.stat .label { font-size: 11.5px; color: var(--tx3); }
.stat strong { font-size: 20px; font-weight: 650; font-family: var(--mono); }
.stat .sub { font-size: 11px; color: var(--tx3); }
.stat.bad strong { color: var(--err-tx); }
.cols { display: grid; grid-template-columns: 1.4fr 1fr; gap: 16px; }
.panel { background: var(--panel); border: 1px solid var(--bd); border-radius: var(--radius); box-shadow: var(--sh); overflow: hidden; }
.ph { display: flex; justify-content: space-between; align-items: baseline; padding: 11px 14px; background: var(--panel2); border-bottom: 1px solid var(--bd); }
.ph h3 { margin: 0; font-size: 13px; font-weight: 650; }
.mini { font-size: 11px; color: var(--tx3); }
.tbl { width: 100%; border-collapse: collapse; font-size: 12px; }
.tbl th { text-align: left; padding: 8px 12px; color: var(--tx3); font-weight: 500; border-bottom: 1px solid var(--bd); }
.tbl td { padding: 7px 12px; border-bottom: 1px solid var(--bd); color: var(--tx2); }
.tbl tr:last-child td { border-bottom: 0; }
.mono { font-family: var(--mono); font-size: 11.5px; }
.empty { color: var(--tx3); text-align: center; padding: 18px 12px; }
.ilist { list-style: none; margin: 0; padding: 4px 0; }
.ilist li { display: flex; gap: 10px; padding: 7px 14px; font-size: 12px; border-bottom: 1px dashed var(--bd); color: var(--tx2); }
.ilist .v { margin-left: auto; color: var(--err-tx); }
@media (max-width: 1200px) { .stats { grid-template-columns: repeat(2, 1fr); } .cols { grid-template-columns: 1fr; } }
</style>
