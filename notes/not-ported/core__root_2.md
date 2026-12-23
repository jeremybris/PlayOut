## The V8 heap figures of the memory log
- Original: upstream/src/main/index.ts (`process.memoryUsage()` passed to `startMemoryLog` as `usage`)
- What it does: every memory.log line names the main process's JavaScript heap (heapUsed, heapTotal) and the memory V8 holds outside it (external), next to its resident size.
- Why it cannot be Rust: these three figures describe V8's garbage-collected heap. The Rust process has no JavaScript engine and no garbage-collected heap, so there is nothing to measure.
- What the Rust port does instead: `usage` in crates/playout-core/src/main_process.rs reports the process's resident size (`host::os::own_process_memory`) as `rss` and 0 for the three heap figures; the per-process working set and private bytes of every line are unchanged.

## The preload script handed to the overlay
- Original: upstream/src/main/index.ts (`preload: join(__dirname, '../preload/index.js')` in `createOverlaySuite`)
- What it does: names Electron's preload script, which runs inside the overlay window with Node access and exposes `window.playout` to the page.
- Why it cannot be Rust: a preload script is an Electron feature (a script with Node access injected into a page). A system web view has no such thing, and the Rust UI is not a JavaScript page that needs a bridge.
- What the Rust port does instead: the field is left out of `OverlaySuiteDeps`; the overlay's page is PlayOut's own UI (`WindowContent::App`), which is given the API object directly (see "Electron's page isolation switches and the preload bridge" in core_host.md).

## Loading the UI from the Vite development server
- Original: upstream/src/main/index.ts (`is.dev && process.env['ELECTRON_RENDERER_URL']` in `loadOverlay`: `win.loadURL(devServerUrl)` instead of `win.loadFile(index.html)`)
- What it does: in a development run the overlay window loads the renderer from electron-vite's dev server, so edits to the UI reload at once.
- Why it cannot be Rust: the dev server serves the TypeScript/React renderer, which the Rust port replaces with a compiled Dioxus UI; there is no URL to load it from.
- What the Rust port does instead: `load_overlay` always loads `WindowContent::App { query }` (the app's own UI with the same query: overlay=1, the extra query, mock=1).

## Window shortcut watching (@electron-toolkit/utils)
- Original: upstream/src/main/index.ts (`app.on('browser-window-created', (_, window) => optimizer.watchWindowShortcuts(window))`)
- What it does: on every new window, turns off Chromium's reload shortcuts (Ctrl+R, F5) in production and binds F12 to the DevTools in development.
- Why it cannot be Rust: it works on Electron's `before-input-event` of a Chromium window and on Chromium's own accelerators; a system web view has neither the event nor those accelerators to remove.
- What the Rust port does instead: nothing is called at start-up; the binary builds its web views without the reload and zoom accelerators (documented in crates/playout-core/src/host.rs).

## Starting PlayOut as "electron.exe <app folder>" in development
- Original: upstream/src/main/index.ts (`startApp` of `runStreamLaunchClient`, and the streaming service's `appCommand`: `"${process.execPath}" "${app.getAppPath()}" --stream-launch` when not packaged)
- What it does: a development run is Electron's own exe with the app folder as its first argument, so Sunshine's app command and the launch client's "start PlayOut" both have to pass that folder.
- Why it cannot be Rust: there is no separate runtime exe; a Rust development build is PlayOut's own executable.
- What the Rust port does instead: both use the running executable alone (`"<exe>" --stream-launch`, plus the `--user-data-dir` switch when one was given); packaged builds behave as before.

## Process-wide handlers for uncaught errors
- Original: upstream/src/main/index.ts (`process.on('uncaughtException', ...)` and `process.on('unhandledRejection', ...)`, both ending in `fatal`)
- What it does: any exception or rejected promise that no code handled anywhere in the main process is logged, the stores are saved, the user is told, and the process exits non-zero.
- Why it cannot be Rust: Rust has no unhandled rejections: a failed task is a `Result` that the code awaiting it must take, and a task nobody awaits cannot fail silently into a global handler.
- What the Rust port does instead: `install_fatal_handlers` sets a panic hook that ends in the same `fatal` (log, bounded save of the stores, error box, exit 1); errors of detached tasks are logged where the original's `.catch` logged them, and a failed start-up (`start` returning an error) calls `fatal("startup failed", ..)` as `main(cli).catch` did.
