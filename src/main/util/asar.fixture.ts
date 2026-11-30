// Test files only: a tiny but valid Electron archive (app.asar), the kind Electron and NW.js games and launchers ship.

/** A valid asar holding `files` (flat names): Electron's patched fs opens it as a folder of them. */
export function asarOf(files: Record<string, Buffer>): Buffer {
  const entries: Record<string, { size: number; offset: string }> = {}
  let offset = 0
  for (const [name, content] of Object.entries(files)) {
    entries[name] = { size: content.length, offset: String(offset) }
    offset += content.length
  }
  const json = Buffer.from(JSON.stringify({ files: entries }))
  const padded = Math.ceil(json.length / 4) * 4
  // The header is a Chromium pickle holding the JSON string, after a pickle holding the header's size.
  const header = Buffer.alloc(8 + padded)
  header.writeUInt32LE(4 + padded, 0)
  header.writeUInt32LE(json.length, 4)
  json.copy(header, 8)
  const size = Buffer.alloc(8)
  size.writeUInt32LE(4, 0)
  size.writeUInt32LE(header.length, 4)
  return Buffer.concat([size, header, ...Object.values(files)])
}

/** An asar holding one file, main.js. */
export const tinyAsar = (): Buffer =>
  asarOf({ 'main.js': Buffer.from("console.log('easter egg')\n") })

/** A file named app.asar that is not an archive (patched fs: "Invalid package"). */
export const notAnAsar = (): Buffer => Buffer.from('this is not an Electron archive\n')
