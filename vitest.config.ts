import { resolve } from 'path'
import { defineConfig } from 'vitest/config'

// Electron's unpatched fs (src/main/util/real-fs.ts) is Node's own fs outside Electron. Run under Electron
// (npm run test:electron) the real 'original-fs' is used, next to Electron's asar-patched 'fs'.
const originalFs = process.versions.electron
  ? {}
  : { 'original-fs': 'node:fs', 'node:original-fs': 'node:fs' }

export default defineConfig({
  resolve: {
    alias: {
      '@shared': resolve('src/shared'),
      '@renderer': resolve('src/renderer/src'),
      ...originalFs
    }
  },
  test: {
    include: ['src/**/*.test.ts', 'src/**/*.test.tsx'],
    environment: 'node',
    testTimeout: 20_000
  }
})
