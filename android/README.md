# PlayOut for Android

The Android build is the same renderer as the desktop app (`src/renderer`), shown in one full-screen WebView. What
the Electron main process does on a PC is done here by `src/renderer/src/api/android` (TypeScript, in the page) on top
of a small Java shell (this folder).

What it does:

- **Installed games.** Every app Android flags as a game shows up on its own (no permission needed). Other apps you
  installed are added hidden: turn on _Show hidden games_ and unhide the ones you want (a streaming app, an emulator).
- **ROM folders like ES-DE.** One subfolder per system (`snes`, `psx`, `gba`, ...) in the ROM folder
  (`/storage/emulated/0/ROMs` unless you choose another). Reading it needs Android's _All files access_, which PlayOut
  asks for when you choose the folder or press Scan.
- **Android emulators.** RetroArch and its cores plus about a hundred standalone emulators (Dolphin, PPSSPP,
  DuckStation, NetherSX2, melonDS, DraStic, Azahar, Eden, M64Plus FZ, Redream, Flycast, MAME4droid, ScummVM, Vita3K,
  ...), started the way ES-DE starts them on Android. Settings › Emulators lists which ones are installed.
- **Box art without accounts.** ROM covers and a screenshot come from the libretro thumbnail collection; Android
  games use their icon.
- **Play tracking, favourites, search, the system bar** (battery, network, volume, brightness), controller, touch and
  TV remote input. PlayOut can be set as the home app (Android settings › Apps › Default apps › Home app).

Not in the Android build: store clients and accounts, streaming between PCs, recompilations, Nucleus Co-op, the
upgrade tools, the in-game overlay, and the metadata services that need an account.

## Build

Needs Node 24, a JDK 17 and the Android SDK (platform 34, build-tools 34). There is no Gradle wrapper in the
repository: use Gradle 8.7 or newer (8.9 is what the Android Gradle plugin 8.5 is tested with).

```sh
# in the repository root
npm ci
npm run build:android-web        # the renderer -> out/android-web
gradle -p android assembleRelease
# -> android/app/build/outputs/apk/release/app-release.apk
```

The Gradle build copies `out/android-web` into the APK's assets itself (`copyWebAssets`), and stops with a message
when the renderer was not built first. The version is the root `package.json` version plus `-android`.

### Signing

`assembleRelease` signs with a release key when these environment variables are set, and with the debug key
otherwise (fine for trying it out; an APK signed with another key cannot update it):

| Variable                    | Meaning                                                    |
| --------------------------- | ---------------------------------------------------------- |
| `PLAYOUT_KEYSTORE`          | Path of the keystore file                                  |
| `PLAYOUT_KEYSTORE_PASSWORD` | Its password                                               |
| `PLAYOUT_KEY_ALIAS`         | The key's alias                                            |
| `PLAYOUT_KEY_PASSWORD`      | The key's password (defaults to the keystore's)            |
| `PLAYOUT_KEYSTORE_TYPE`     | Optional: `pkcs12` for a `.p12` keystore made with OpenSSL |

## Working on it without a device

```sh
npm run dev:android-web
```

then open `http://localhost:5175/?android=1`. The page runs the real Android API against a stand-in for the shell
(`src/renderer/src/api/android/dev-bridge.ts`): a few fake apps, a small fake ROM folder, files kept in the browser's
localStorage, and launches logged to the console (`window.__playoutAndroidDev.launches`). `&files=denied` starts
without the storage permission.

Unit tests: `npx vitest run src/renderer/src/api/android`.

## How the page and the shell talk

`window.PlayOutAndroid.invoke(callId, method, argsJson)` runs a method of `Bridge.java` on a background thread; the
answer comes back as `window.__playoutAndroid.resolve(callId, ok, json)`. The shell pushes events with
`window.__playoutAndroid.event(name, json)`: `status` (system bar), `pads` (controller state), `pause` / `resume`
(PlayOut left or returned to the front: this is how a play session ends), `back`, `packages` (an app was installed
or removed). `src/renderer/src/api/android/bridge.ts` lists every method with its arguments and result.

| File                 | What it is                                                                         |
| -------------------- | ---------------------------------------------------------------------------------- |
| `MainActivity.java`  | The WebView, the asset host, immersive mode, key and motion events                 |
| `Bridge.java`        | `window.PlayOutAndroid`: apps, intents, files, downloads, pickers, settings pages  |
| `PadReader.java`     | Controllers as standard-mapping gamepad state (consumed, so no doubled arrow keys) |
| `SystemWatcher.java` | Battery, network, Bluetooth, volume, brightness; package changes                   |
| `AppArt.java`        | Icon, cover and backdrop of an installed app, drawn from its launcher icon         |
| `WebFiles.java`      | Serves the renderer (APK assets) and the media cache to the page                   |

## Emulator data

`src/renderer/src/api/android/data/*.json` is generated from ES-DE's Android `es_systems.xml` and
`es_find_rules.xml` (verbatim copies in `docs/research/esde-android`, MIT License):

```sh
node scripts/build-android-systems.mjs          # regenerate
node scripts/build-android-systems.mjs --check  # verify the committed files are up to date
```
