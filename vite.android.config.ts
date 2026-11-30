// The web bundle of PlayOut for Android: the renderer (src/renderer) together with the parts of the main process
// that run on Android (android/web/backend), built into the Android project's assets. Node and Electron modules the
// main-process code imports resolve to the shims of android/web/shims. `npm run dev:android` serves the same page in
// a browser with an in-memory stand-in for the Android shell (android/web/backend/native-fake.ts).
import react from '@vitejs/plugin-react'
import { resolve } from 'path'
import { defineConfig, type Plugin } from 'vite'

// Forward slashes, as Vite names modules: a shim reached by alias and by relative import must be one module.
const shim = (name: string): string => resolve('android/web/shims', name).split('\\').join('/')

const NODE_SHIMS: Record<string, string> = {
  fs: shim('fs.ts'),
  // Electron's unpatched fs (src/main/util/real-fs.ts): Android has no asar archives, the same shim serves both.
  'original-fs': shim('fs.ts'),
  'fs/promises': shim('fs-promises.ts'),
  path: shim('path.ts'),
  os: shim('os.ts'),
  crypto: shim('crypto.ts'),
  child_process: shim('child_process.ts'),
  url: shim('url.ts'),
  util: shim('util.ts'),
  electron: shim('electron.ts')
}

/** `fs` and `node:fs` alike, and main/logger.ts (electron-log) by its resolved path. */
function nodeShims(): Plugin {
  const logger = resolve('src/main/logger.ts').replace(/\\/g, '/')
  return {
    name: 'playout-android-node-shims',
    enforce: 'pre',
    async resolveId(source, importer, options) {
      const bare = source.startsWith('node:') ? source.slice(5) : source
      if (NODE_SHIMS[bare]) return NODE_SHIMS[bare]
      if (importer && source.startsWith('.') && /logger$/.test(source)) {
        const resolved = await this.resolve(source, importer, { ...options, skipSelf: true })
        if (resolved && resolved.id.replace(/\\/g, '/') === logger) return shim('logger.ts')
      }
      return null
    }
  }
}

export default defineConfig({
  root: resolve('android/web'),
  base: './',
  plugins: [nodeShims(), react()],
  resolve: {
    alias: {
      '@renderer': resolve('src/renderer/src'),
      '@shared': resolve('src/shared')
    }
  },
  server: { port: 5175, strictPort: false },
  build: {
    outDir: resolve('android/app/src/main/assets/www'),
    emptyOutDir: true,
    target: 'chrome100',
    chunkSizeWarningLimit: 8000
  }
})
