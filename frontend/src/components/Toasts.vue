<script setup lang="ts">
import { useDevice } from '../stores/device'
const dev = useDevice()
</script>

<template>
  <div class="toasts">
    <transition-group name="toast">
      <div v-for="t in dev.toasts" :key="t.id" class="toast" :class="t.kind">
        <div class="line">
          <span class="glyph">{{ t.kind === 'ok' ? '✓' : t.kind === 'err' ? '!' : 'i' }}</span>
          <span class="text">{{ t.text }}</span>
        </div>
        <div v-if="t.detail" class="detail">{{ t.detail }}</div>
      </div>
    </transition-group>
  </div>
</template>

<style scoped>
.toasts { position: fixed; right: 20px; bottom: 20px; display: flex; flex-direction: column; gap: 8px; z-index: 60; max-width: 380px; }
.toast { background: var(--panel); border: 1px solid var(--bd2); border-left: 3px solid var(--ac); border-radius: 9px; box-shadow: var(--sh); padding: 10px 12px; }
.toast.ok { border-left-color: var(--ok); }
.toast.err { border-left-color: var(--err); }
.line { display: flex; gap: 8px; align-items: flex-start; font-size: 13px; color: var(--tx); }
.glyph { width: 16px; height: 16px; flex: none; display: inline-flex; align-items: center; justify-content: center; border-radius: 50%; font-size: 11px; font-weight: 700; background: var(--ac-tint); color: var(--ac-tx); }
.toast.ok .glyph { background: color-mix(in srgb, var(--ok) 18%, transparent); color: var(--ok-tx); }
.toast.err .glyph { background: color-mix(in srgb, var(--err) 18%, transparent); color: var(--err-tx); }
.detail { margin-top: 4px; margin-left: 24px; font-size: 12px; color: var(--tx3); }
.toast-enter-active, .toast-leave-active { transition: all var(--t) ease; }
.toast-enter-from, .toast-leave-to { opacity: 0; transform: translateY(6px); }
</style>
