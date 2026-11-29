// electron-builder afterPack hook (electron-builder.yml). The Linux packages leave out the helpers that are Windows
// programs: Nucleus Co-op, the Xbox and PS5 package helpers and the in-game overlay (about 60 MB). They sit in
// resources/, which ships unpacked beside app.asar, so they are removed from the packed folder; nothing on Linux
// reads them (src/shared/host-platform.ts). Windows builds are left exactly as they were.
/* eslint-disable @typescript-eslint/no-require-imports -- electron-builder loads hooks as CommonJS */
const { rm } = require('node:fs/promises')
const { join } = require('node:path')

const WINDOWS_ONLY = ['coop', 'xbox', 'ps5pkg', 'ingame']

exports.default = async function afterPack(context) {
  if (context.electronPlatformName !== 'linux') return
  const resources = join(context.appOutDir, 'resources', 'app.asar.unpacked', 'resources')
  for (const name of WINDOWS_ONLY) await rm(join(resources, name), { recursive: true, force: true })
}
