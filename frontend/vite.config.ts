import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'

// Built assets are served by bt-debugd (backend) from 127.0.0.1 — no CDN, fully offline.
export default defineConfig({
  plugins: [vue()],
  build: { outDir: 'dist', assetsInlineLimit: 0 },
  server: { host: '127.0.0.1', port: 5173 },
})
