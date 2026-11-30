// Node's `path` (POSIX flavour) for the Android build. Android paths are POSIX paths, so the reused main-process
// code joins and splits them exactly as it would on Linux.

export const sep = '/'
export const delimiter = ':'

function normalizeParts(parts: string[], allowAboveRoot: boolean): string[] {
  const out: string[] = []
  for (const part of parts) {
    if (!part || part === '.') continue
    if (part === '..') {
      if (out.length && out[out.length - 1] !== '..') out.pop()
      else if (allowAboveRoot) out.push('..')
    } else out.push(part)
  }
  return out
}

export function isAbsolute(p: string): boolean {
  return p.startsWith('/')
}

export function normalize(p: string): string {
  if (!p) return '.'
  const absolute = isAbsolute(p)
  const trailing = p.endsWith('/')
  let out = normalizeParts(p.split('/'), !absolute).join('/')
  if (!out && !absolute) out = '.'
  if (out && trailing) out += '/'
  return (absolute ? '/' : '') + out
}

export function join(...parts: string[]): string {
  const joined = parts.filter((p) => typeof p === 'string' && p.length).join('/')
  return joined ? normalize(joined) : '.'
}

export function resolve(...parts: string[]): string {
  let resolved = ''
  for (let i = parts.length - 1; i >= 0 && !isAbsolute(resolved); i--) {
    const p = parts[i]
    if (p) resolved = resolved ? `${p}/${resolved}` : p
  }
  if (!isAbsolute(resolved)) resolved = `/${resolved}`
  return '/' + normalizeParts(resolved.split('/'), false).join('/')
}

export function dirname(p: string): string {
  if (!p) return '.'
  const trimmed = p.length > 1 ? p.replace(/\/+$/, '') : p
  const at = trimmed.lastIndexOf('/')
  if (at < 0) return '.'
  if (at === 0) return '/'
  return trimmed.slice(0, at)
}

export function basename(p: string, ext?: string): string {
  const trimmed = p.replace(/\/+$/, '')
  let base = trimmed.slice(trimmed.lastIndexOf('/') + 1)
  if (ext && base.endsWith(ext) && base !== ext) base = base.slice(0, -ext.length)
  return base
}

export function extname(p: string): string {
  const base = basename(p)
  const at = base.lastIndexOf('.')
  return at <= 0 ? '' : base.slice(at)
}

export function relative(from: string, to: string): string {
  const a = resolve(from).split('/').filter(Boolean)
  const b = resolve(to).split('/').filter(Boolean)
  let i = 0
  while (i < a.length && i < b.length && a[i] === b[i]) i++
  return [...a.slice(i).map(() => '..'), ...b.slice(i)].join('/')
}

export interface ParsedPath {
  root: string
  dir: string
  base: string
  ext: string
  name: string
}

export function parse(p: string): ParsedPath {
  const base = basename(p)
  const ext = extname(p)
  const dir = dirname(p)
  return {
    root: isAbsolute(p) ? '/' : '',
    dir: dir === '.' && !p.includes('/') ? '' : dir,
    base,
    ext,
    name: ext ? base.slice(0, -ext.length) : base
  }
}

export function format(p: Partial<ParsedPath>): string {
  const base = p.base ?? `${p.name ?? ''}${p.ext ?? ''}`
  const dir = p.dir ?? p.root ?? ''
  if (!dir) return base
  return dir.endsWith('/') ? dir + base : `${dir}/${base}`
}

export function toNamespacedPath(p: string): string {
  return p
}

const posix = {
  sep,
  delimiter,
  isAbsolute,
  normalize,
  join,
  resolve,
  dirname,
  basename,
  extname,
  relative,
  parse,
  format,
  toNamespacedPath
}

/**
 * `path.win32` is asked for by code that handles Windows paths whatever the host is (store manifests, ES-DE
 * gamelists). Those paths do not exist on Android; the POSIX functions with both separators accepted are enough for
 * the string work done on them.
 */
const win32 = {
  ...posix,
  sep: '\\',
  delimiter: ';',
  isAbsolute: (p: string): boolean => /^([a-zA-Z]:)?[\\/]/.test(p),
  normalize: (p: string): string => normalize(p.replace(/\\/g, '/')).replace(/\//g, '\\'),
  join: (...parts: string[]): string =>
    join(...parts.map((p) => p.replace(/\\/g, '/'))).replace(/\//g, '\\'),
  resolve: (...parts: string[]): string =>
    join(...parts.map((p) => p.replace(/\\/g, '/'))).replace(/\//g, '\\'),
  dirname: (p: string): string => dirname(p.replace(/\\/g, '/')).replace(/\//g, '\\'),
  basename: (p: string, ext?: string): string => basename(p.replace(/\\/g, '/'), ext),
  extname: (p: string): string => extname(p.replace(/\\/g, '/')),
  relative: (a: string, b: string): string =>
    relative(a.replace(/\\/g, '/'), b.replace(/\\/g, '/')).replace(/\//g, '\\'),
  parse: (p: string): ParsedPath => parse(p.replace(/\\/g, '/'))
}

export { posix, win32 }
export default { ...posix, posix, win32 }
