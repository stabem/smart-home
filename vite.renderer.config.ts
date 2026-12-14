import { defineConfig } from 'vite'
import { resolve } from 'node:path'

export default defineConfig({
  root: resolve('src/renderer'),
  // Relative asset URLs, so the bundle does not depend on where it is served from.
  base: './',
  build: { outDir: resolve('dist'), emptyOutDir: true }
})
