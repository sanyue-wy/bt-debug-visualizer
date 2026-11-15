<script setup lang="ts">
/** Second confirmation for destructive/device-visible actions (R?/AC-07/AC-18):
 *  shows what changes, what does not, and the exact scope before the user commits. */
import { useDevice } from '../stores/device'
const dev = useDevice()
</script>

<template>
  <Teleport to="body">
    <div v-if="dev.confirmState" class="mask" @click.self="dev.resolveConfirm(false)">
      <div class="dialog" role="dialog" aria-modal="true">
        <h2>{{ dev.confirmState.title }}</h2>
        <dl>
          <template v-for="l in dev.confirmState.lines" :key="l.label">
            <dt>{{ l.label }}</dt>
            <dd>{{ l.value }}</dd>
          </template>
        </dl>
        <footer>
          <button class="btn" @click="dev.resolveConfirm(false)">取消</button>
          <button class="btn" :class="dev.confirmState.danger ? 'danger' : 'primary'" @click="dev.resolveConfirm(true)">
            {{ dev.confirmState.okText }}
          </button>
        </footer>
      </div>
    </div>
  </Teleport>
</template>

<style scoped>
.mask { position: fixed; inset: 0; background: rgba(8, 24, 28, .38); display: flex; align-items: center; justify-content: center; z-index: 70; }
.dialog { width: min(460px, calc(100vw - 40px)); background: var(--panel); border: 1px solid var(--bd2); border-radius: 14px; box-shadow: 0 24px 64px rgba(8, 30, 38, .28); padding: 20px 22px; }
h2 { margin: 0 0 14px; font-size: 16px; color: var(--tx); }
dl { margin: 0; display: grid; grid-template-columns: 88px 1fr; gap: 8px 12px; }
dt { color: var(--tx3); font-size: 12px; }
dd { margin: 0; color: var(--tx2); font-size: 13px; }
footer { display: flex; justify-content: flex-end; gap: 10px; margin-top: 20px; }
.btn { padding: 7px 16px; border-radius: 8px; border: 1px solid var(--bd2); background: var(--panel); color: var(--tx2); cursor: pointer; font-size: 13px; }
.btn.primary { background: var(--ac-tint); border-color: var(--ac); color: var(--ac-tx); font-weight: 600; }
.btn.danger { background: color-mix(in srgb, var(--err) 14%, transparent); border-color: var(--err); color: var(--err-tx); font-weight: 600; }
.btn:hover { filter: brightness(.98); }
</style>
