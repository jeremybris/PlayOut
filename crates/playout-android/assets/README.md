# PlayOut for Android

PlayOut's console-style launcher on Android phones, tablets, handhelds and Android TV: your installed Android games
and your ROMs in one library, started in the emulator apps you have.

It is the same PlayOut, not a rewrite. The Android app is PlayOut's own interface and PlayOut's own backend code,
built from the same source files as the Windows app, with Android standing in for Windows where the two differ.
Rebuilding the APK picks up whatever changed in the shared code.

## Install

Download `PlayOut-<version>-android.apk` from the releases page and open it on the device (Android asks you to allow
installing from that source the first time). Android 7.0 or newer.

On the first start PlayOut asks for **All files access**. It needs it to read your ROM folder and to hand ROM files
to emulators; Android games work without it.

## What it does

| Feature                | On Android                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Installed games        | Every app Android marks as a game is found by a scan, with its icon and a cover drawn from it. Other apps you installed (a streaming app, an emulator) are added hidden: turn on **Show hidden games** and unhide the ones you want. Apps installed or removed while PlayOut runs are picked up.                                                                                                                                           |
| ROM folders like ES-DE | The same scanner as on Windows: one subfolder per system, nested folders, `.m3u` playlists, cleaned titles. An existing `ROMs` folder (ES-DE's default) is found on the first start; **Settings › Library** chooses or generates another.                                                                                                                                                                                                  |
| Emulators              | 105 Android emulators across 180 systems, from ES-DE's Android definitions: RetroArch and its cores, Dolphin, DuckStation, PPSSPP, AetherSX2 / NetherSX2, melonDS, Azahar, Eden, Vita3K, M64Plus FZ and the rest. Installed ones are detected.                                                                                                                                                                                             |
| Launching              | A ROM starts in the system's first installed emulator, or the one you chose for the system or the game (the Play button's menu lists them). An app starts through its own launcher activity.                                                                                                                                                                                                                                               |
| Artwork and metadata   | ROM covers without any account or key, from the libretro thumbnail collection. Signed in under **Settings › Metadata**, the same scrapers as on Windows add the rest: SteamGridDB, IGDB, ScreenScraper, TheGamesDB. HowLongToBeat times, the PlayOut database and cloud metadata need no sign-in. Review scores: ROM games' Final Score from Game Mag Ratings (no sign-in), else IGDB's rating. ES-DE gamelists and media can be imported. |
| Play tracking          | Sessions, play time, last played and play count. A session lasts from the launch until PlayOut is in front again.                                                                                                                                                                                                                                                                                                                          |
| Console UI             | The whole interface: home, library tabs, filters, search, game pages, the edit sheet, quick panel, settings, every language. Touch, controllers (read natively, so a D-pad press is never also an arrow key), a TV remote or a keyboard. PlayOut can be the home app (Android settings › Apps › Default apps › Home app).                                                                                                                  |
| System                 | Battery, network, volume and brightness in the status bar and quick panel; shortcuts to Android's settings.                                                                                                                                                                                                                                                                                                                                |

## What is not there

These exist only where Windows does, and their menus are left out on Android:

- The PC stores (Steam, Epic, GOG, EA, Battle.net, Ubisoft, Xbox), their accounts, installs and achievements.
- PeerParty (LAN play and split-screen: it has no Android build), the Upgrade menu (DLSS, OptiScaler, compression),
  recompilations, VR mods, Convert.
- Streaming (hosting with Sunshine, playing with Moonlight) and the Emulation folder sync between PCs.
- PlayOut installing and updating emulators: on Android they come from an app store.
- The in-game overlay and home button, power profiles, sleep and shut down (Android's own).
- RetroAchievements sign-in and lists (the emulators' own RetroAchievements support still works).
- Updating itself: a new version is a new APK from the releases page.

## How it is built

```
android/
  app/        the Android project: a full-screen WebView and the native bridge (Java)
  web/        what differs from Windows on the JavaScript side
    backend/  PlayOut's backend for Android: wires the shared services, replaces the Windows-only ones
    shims/    fs, path, crypto, electron... for the main-process code that runs inside the WebView
```

On Windows the interface (the renderer) talks to Electron's main process over IPC. Android has no main process, so
the same services run in the WebView beside the renderer:

```
renderer  ->  window.playout  ->  src/main/ipc/handlers.ts (unchanged)  ->  services
```

- **Shared as they are:** the settings, library and session stores, the library service, the scan service, the ROM
  scanner and system catalog, the ES-DE importer, the metadata service with every scraper, the image cache, the PlayOut
  database and the metadata cloud. They are Node code; `android/web/shims` gives them `fs`, `path`, `crypto` and
  the rest on top of the native bridge, and `fetch` goes through Android's HTTP client (the scrapers' hosts send no
  CORS headers).
- **Written for Android:** installed apps as a source (`backend/apps.ts`), account-free box art
  (`backend/box-art.ts`), the controller reader (`PadReader.java`), emulators as packages and commands as
  intents (`backend/emulation.ts`, from `resources/systems/android`), launching and session timing
  (`backend/launcher.ts`), the system status (`backend/system.ts`), and the Java bridge
  (`app/src/main/java/com/playout/app`).
- **Answering "not here":** the Windows-only services (`backend/unsupported.ts`). The renderer hides their entries
  where `isAndroid` is true (`src/renderer/src/lib/platform.ts`).

A feature added to the shared code reaches Android with the next build. A feature that needs Windows itself needs an
Android counterpart in `android/web/backend` (or an entry in `unsupported.ts` and an `isAndroid` check until it has
one); `npm run build:android:web` typechecks the Android backend against the shared types, so a new service the
handlers require does not go unnoticed.

## Build

Needs Node, a JDK 17 and the Android SDK (platform 35, build-tools). `android/local.properties` names the SDK
(`sdk.dir=...`).

```
npm install
npm run build:android:web      # typecheck, generate the Android systems, bundle into android/app/src/main/assets/www
cd android
gradlew assembleRelease        # app/build/outputs/apk/release/app-release.apk
```

`npm run dev:android` serves the Android build in a browser with an in-memory stand-in for the device
(`backend/native-fake.ts`): the quickest way to work on it.

The release is signed with the keystore named in `android/keystore.properties` (`storeFile`, `storePassword`,
`keyAlias`, `keyPassword`; neither file is in the repository). Without it the release build is signed with the
debug key. Android only installs an update over an app signed with the same key, so keep the keystore.

`node scripts/build-systems-android.mjs` regenerates `resources/systems/android` from ES-DE's Android
`es_systems.xml` and `es_find_rules.xml` (copies in `docs/research/esde-android`, MIT License).

## Not tested yet

PlayOut for Android was run in the Android 15 emulator: scanning ROMs, libretro covers, the PlayOut database and
HowLongToBeat over the network, starting an app, session timing, touch, D-pad and Back. Starting ROMs in real
emulator apps and a physical controller were not tested there: the intents follow ES-DE's definitions, which are
what those emulators are started with by ES-DE itself.
