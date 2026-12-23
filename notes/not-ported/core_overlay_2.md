# In-game overlay, main side (upstream/src/main/overlay/ingame: frame-pump, gate, helper, pipe-server, protocol, service)

All six files are ported to `crates/playout-core/src/overlay/ingame/`. Only the Electron-only parts below have no
Rust counterpart.

## The offscreen window's Electron web preferences (`preload`, `sandbox`, `contextIsolation`, `nodeIntegration`, `useSharedTexture`)
- Original: upstream/src/main/overlay/ingame/frame-pump.ts (`framePumpOptions(preload, scale)`, `FramePumpDeps.preload`),
  upstream/src/main/overlay/ingame/service.ts (`IngameOverlayDeps.preload`)
- What it does: gives the offscreen overlay page Electron's preload script (the bridge that exposes the IPC API to the
  page), keeps the page sandboxed and without Node, and asks Chromium for bitmap frames rather than a shared GPU
  texture.
- Why it cannot be Rust: these are switches of Electron's renderer process. The Rust host (`crate::host`) has no
  preload script and no Node integration to turn off (the page is PlayOut's own UI and reaches the API through the
  host), and its `WindowEvent::Paint` always carries a bitmap, so there is nothing for the options to configure.
- What the Rust port does instead: left out. `frame_pump_options(scale)` takes the scale only and builds on
  `overlay_window_options()`, with `WindowKind::Offscreen` and `OffscreenOptions { device_scale_factor }`; the
  `preload` fields of the two deps structs are gone.

## The fake window seam (`FramePumpDeps.createWindow`, `PumpWin`, `PumpImage`)
- Original: upstream/src/main/overlay/ingame/frame-pump.ts
- What it does: lets a test hand the pump a hand-written object in place of Electron's `BrowserWindow`.
- Why it cannot be Rust: the window is the host's `BrowserWindow` handle (a window id plus the host), not an object a
  test can substitute method by method.
- What the Rust port does instead: replaced by `FramePumpDeps.host: Option<Arc<dyn Host>>`; the tests run the pump on
  `host::testing::FakeHost`. `PumpWin`, `PumpImage` and `PaintRect` are kept as aliases of the host's types.
