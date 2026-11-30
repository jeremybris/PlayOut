// Node's `url` for the Android build.
export const URL = globalThis.URL
export const URLSearchParams = globalThis.URLSearchParams

export function pathToFileURL(path: string): URL {
  return new globalThis.URL('file://' + path.split('/').map(encodeURIComponent).join('/'))
}

export function fileURLToPath(url: string | URL): string {
  return decodeURIComponent(new globalThis.URL(String(url)).pathname)
}

export default { URL, URLSearchParams, pathToFileURL, fileURLToPath }
