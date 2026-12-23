## Offscreen rendering with dirty rectangles (the in-game overlay's frames)
- Original: upstream/src/main/overlay/ingame/frame-pump.ts (`webPreferences.offscreen`, `webContents.on('paint')`, `setFrameRate`, `startPainting`, `stopPainting`, `invalidate`)
- What it does: a hidden BrowserWindow renders the overlay page into bitmaps; Chromium calls back for every frame with the rectangle that changed, and those pixels are sent into the game.
- Why it cannot be Rust: offscreen rendering is a feature of Chromium's embedding layer that Electron exposes. The system web view the Rust port draws with (WebView2 through wry) only draws into a window; it has no "paint into a bitmap" mode and reports no changed rectangles.
- What the Rust port does instead: the seam is kept (`WindowKind::Offscreen`, `WebPreferences::offscreen`, `WindowEvent::Paint`, `set_frame_rate` / `start_painting` / `stop_painting` / `invalidate` in crates/playout-core/src/host.rs), so the frame pump is ported unchanged. The binary produces the frames by capturing a web view that is not on screen (Windows.Graphics.Capture), which gives whole frames; it finds `PaintFrame::dirty` by comparing each frame with the one before (see bin.md). A host that cannot do that fails `create_window` for an offscreen page, and the overlay opens as a window, as it already does when the in-game overlay is unavailable.

## Scripts in an isolated world
- Original: upstream/src/main/web-viewer/viewer.ts (`webContents.executeJavaScriptInIsolatedWorld(SCROLL_WORLD, ...)`)
- What it does: the controller's scroll of the in-app web viewer runs `window.scrollBy(...)` in a JavaScript world of its own, which the page's scripts cannot see or replace.
- Why it cannot be Rust: isolated worlds are a Chromium content-script feature that Electron exposes; WebView2 runs every injected script in the page's own world.
- What the Rust port does instead: replaced by `WindowHost::execute_javascript`, which runs in the page's world. The script is still only a clamped number passed to `window.scrollBy`; a page that replaced `scrollBy` could at most change how it scrolls itself.

## Electron's page isolation switches and the preload bridge
- Original: upstream/src/main/window.ts, overlay/overlay-window.ts, overlay/ingame/frame-pump.ts, accounts/auth-window.ts, web-viewer/viewer.ts (`webPreferences.preload`, `sandbox`, `contextIsolation`, `nodeIntegration`, `nodeIntegrationInSubFrames`, `webSecurity`, `webviewTag`, `safeDialogs`)
- What it does: keeps Node out of every page and exposes PlayOut's API (`window.playout`) only through the preload script of PlayOut's own windows.
- Why it cannot be Rust: these switch off things only Electron has (Node inside a page, the `<webview>` tag, a preload script with Node access). A system web view has none of them, so there is nothing to switch.
- What the Rust port does instead: left out. The same guarantee comes from the structure: only `WindowContent::App` (PlayOut's own UI) is given the API object; a window that shows a store's or Steam's page gets no bridge at all.

## Custom scheme privileges
- Original: upstream/src/main/media-protocol.ts (`protocol.registerSchemesAsPrivileged`), upstream/src/main/media/music-protocol.ts (`MUSIC_SCHEME`)
- What it does: declares `media://` and `playout-music://` to Chromium as standard, secure, streaming schemes that `fetch` may use, so pages can load covers and the `<audio>` element can seek in music files.
- Why it cannot be Rust: how a custom scheme is treated is decided inside the web view engine. WebView2 has no such list of privileges (wry serves a custom scheme there as `http://<scheme>.localhost/...`), and it takes a whole answer body, not a stream it can cancel.
- What the Rust port does instead: the declaration is kept as data (`CustomScheme`, `Privileges`, `WindowHost::register_schemes_as_privileged`) and the binary registers each scheme as closely as its engine allows; the handlers are ported as `ProtocolHandler`s. A ranged answer names the file and the byte range (`ProtocolBody::File`), so the host reads just the bytes asked for instead of streaming. The UI has to write the address form the web view serves the scheme under; the stored `media://...` addresses do not change.

## Sign-in sessions kept by Electron's Chromium
- Original: upstream/src/main/accounts/auth-window.ts (`persist:account-<source>` partitions), stored by Electron under `<userData>/Partitions/`
- What it does: keeps each store's cookies and site storage between runs, so the hidden loaders can renew a store's credentials without the user signing in again.
- Why it cannot be Rust: the data is a Chromium profile written by Electron (cookies encrypted with a key in Electron's own `Local State`). A WebView2 profile is laid out differently and cannot adopt it.
- What the Rust port does instead: the partitions start empty in `<userData>/WebView/Partitions/<name>` (`WindowHost::partition_data_dir`); Electron's old folders are left untouched. A store whose credentials are renewed from its cookie session asks for one new sign-in after the move to the Rust build; what PlayOut keeps in its own files (accounts.json, library.json, settings.json) is read as before.

## Request headers the engine adds
- Original: upstream/src/main/accounts/auth-window.ts (`session.webRequest.onBeforeSendHeaders`)
- What it does: shows a store importer every header of the matching requests, including the ones Chromium adds itself (`Cookie`).
- Why it cannot be Rust: WebView2 reports a request's headers before the network stack adds its own; the `Cookie` header is never among them.
- What the Rust port does instead: `WebPreferences::request_filter` / `WindowEvent::Request` carry the headers the engine does show (those the page set, such as `Authorization`), and `WindowHost::cookies` reads a partition's cookies for an importer that needs them.

## Background throttling per page
- Original: upstream/src/main/window.ts (`backgroundThrottling: false`, `webContents.setBackgroundThrottling`), upstream/src/main/index.ts (the window-park wiring)
- What it does: tells Chromium, page by page and while PlayOut runs, whether a page that is out of sight may be slowed down and lose its tiles.
- Why it cannot be Rust: it is a per-page Chromium switch only Electron exposes; WebView2 offers process-wide command-line switches and a memory target, not this call.
- What the Rust port does instead: `WindowHost::set_background_throttling` and `WebPreferences::background_throttling` are kept, and the binary maps them to what its web view has (the controller's visibility and memory target). Parking the main window, which frees far more, is ported in full.

## Whether the developer tools are open
- Original: upstream/src/main/index.ts (`webContents.isDevToolsOpened()` in the park's `blocked()`)
- What it does: keeps the main window's page from being unloaded while its developer tools are open.
- Why it cannot be Rust: WebView2 can open its developer tools but does not say whether they are open.
- What the Rust port does instead: `WindowHost::is_devtools_open` is kept; a host answers `true` only for tools it opened itself, `false` otherwise (release builds are made without developer tools).

## Differential update downloads
- Original: the `electron-updater` package used by upstream/src/main/updates/index.ts
- What it does: when a release has a `.blockmap`, only the changed blocks of the installer are downloaded.
- Why it cannot be Rust: nothing prevents it; it was left out. The block map format belongs to electron-builder's packaging, and the Rust build's installer is not made by electron-builder.
- What the Rust port does instead: `host::updater::AppUpdater` downloads the whole installer and checks its sha512 against `latest.yml`; what gets installed is the same.
