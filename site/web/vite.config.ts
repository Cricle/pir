import { fileURLToPath, URL } from 'node:url'
import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import tailwindcss from '@tailwindcss/vite'

// The site is served by the `pir-site` Rust server. The build emits into
// `site/web/dist`, which that server reads from disk at request time — so a
// `vite build --watch` session keeps the running site current without a
// restart.
//
// `base` must be absolute: the app uses history routing, so a page at
// `/docs/cli` would resolve a relative `./assets/...` against `/docs/`.
export default defineConfig({
  base: '/',
  plugins: [vue(), tailwindcss()],
  resolve: {
    alias: {
      '@': fileURLToPath(new URL('./src', import.meta.url)),
    },
  },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    target: 'es2022',
    cssCodeSplit: true,
    reportCompressedSize: true,
    rollupOptions: {
      output: {
        manualChunks: {
          shiki: ['shiki'],
          search: ['minisearch'],
        },
      },
    },
  },
  server: {
    port: 5173,
    proxy: {
      '/api': {
        target: 'http://127.0.0.1:8787',
        changeOrigin: true,
      },
    },
  },
})
