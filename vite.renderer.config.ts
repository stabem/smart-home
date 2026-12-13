import { defineConfig } from 'vite'
import { resolve } from 'node:path'

export default defineConfig({
  root: resolve('src/renderer'),
  // Relative asset URLs: the same bundle is served by Tauri and opened by Electron from disk.
  base: './',
  build: { outDir: resolve('dist'), emptyOutDir: true }
})
