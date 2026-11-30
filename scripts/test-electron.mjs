// Runs vitest inside Electron (as Node, ELECTRON_RUN_AS_NODE=1), where `fs` is Electron's asar-patched one, as in
// PlayOut's main process: `npm run test:electron` runs the app.asar tests, `npm run test:electron -- <files>` others.
// Plain `npm run test:unit` runs the same files in Node, where 'original-fs' is Node's fs (vitest.config.ts).
import { spawnSync } from 'node:child_process'
import { createRequire } from 'node:module'
import { fileURLToPath } from 'node:url'

const require = createRequire(import.meta.url)
/** In Node, the electron package's main export is the path of Electron's program. */
const electron = require('electron')
const vitest = fileURLToPath(new URL('../node_modules/vitest/vitest.mjs', import.meta.url))
const ASAR_TESTS = [
  'src/main/util/real-fs.test.ts',
  'src/main/util/fs.test.ts',
  'src/main/recomp/install-asar.test.ts'
]
const files = process.argv.slice(2)
const result = spawnSync(electron, [vitest, 'run', ...(files.length ? files : ASAR_TESTS)], {
  stdio: 'inherit',
  env: { ...process.env, ELECTRON_RUN_AS_NODE: '1' }
})
if (result.error) console.error(result.error)
process.exit(result.status ?? 1)
