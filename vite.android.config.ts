// The renderer as the Android app ships it (android/): `npm run build:android-web` writes out/android-web, which
// the Gradle build copies into the APK's assets and the WebView serves from https://appassets.androidplatform.net/.
// `npm run dev:android-web` serves the same page in a browser; open it with `?android=1` to run the Android API on
// the shell's stand-in (src/renderer/src/api/android/dev-bridge.ts).
import react from '@vitejs/plugin-react'
import { resolve } from 'path'
import { defineConfig, type Plugin } from 'vite'

/** The art the shell draws from an app's icon (/appicon, /appcover, /apphero): a coloured tile with its initial. */
function devAppArt(): Plugin {
  return {
    name: 'playout-android-dev-app-art',
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const match = /^\/(appicon|appcover|apphero)\/([^?]+)\.png/.exec(req.url ?? '')
        if (!match) return next()
        const [, kind, encoded] = match
        const name = decodeURIComponent(encoded)
        const hue = [...name].reduce((n, c) => (n * 31 + c.charCodeAt(0)) % 360, 7)
        const [w, h] =
          kind === 'appicon' ? [256, 256] : kind === 'appcover' ? [600, 900] : [1280, 720]
        const letter = (name.split('.').pop() ?? '?').charAt(0).toUpperCase()
        const size = Math.min(w, h) * 0.4
        const svg =
          `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">` +
          `<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="hsl(${hue} 60% 42%)"/>` +
          `<stop offset="1" stop-color="hsl(${(hue + 40) % 360} 55% 18%)"/></linearGradient></defs>` +
          `<rect width="${w}" height="${h}" fill="url(#g)"/>` +
          (kind === 'apphero'
            ? ''
            : `<text x="50%" y="50%" font-family="sans-serif" font-weight="700" font-size="${size}" fill="#fff" ` +
              `text-anchor="middle" dominant-baseline="central">${letter}</text>`) +
          `</svg>`
        res.setHeader('Content-Type', 'image/svg+xml')
        res.end(svg)
      })
    }
  }
}

export default defineConfig({
  root: resolve('src/renderer'),
  // Relative URLs: the page is served from the root of the WebView's asset host, and opens from a folder as well.
  base: './',
  plugins: [react(), devAppArt()],
  resolve: {
    alias: {
      '@renderer': resolve('src/renderer/src'),
      '@shared': resolve('src/shared')
    }
  },
  server: { port: 5175, strictPort: false },
  build: {
    outDir: resolve('out/android-web'),
    emptyOutDir: true,
    // Android System WebView 100+ (Android 8 devices update it through the Play Store).
    target: 'chrome100'
  }
})
