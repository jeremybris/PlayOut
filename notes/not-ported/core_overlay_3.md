## The overlay window's preload script and Electron-only web preferences
- Original: upstream/src/main/overlay/overlay-window.ts (`overlayWindowOptions(preload)`, `OverlayWindowDeps.preload`)
- What it does: gives the overlay's BrowserWindow the path of Electron's preload script (the IPC bridge) and sets `sandbox`, `contextIsolation` and `nodeIntegration` on its page.
- Why it cannot be Rust: there is no preload bridge and no Node in a page here; the overlay's page is PlayOut's own Dioxus UI, which calls the API trait directly (`host.rs`: these web preferences have no counterpart).
- What the Rust port does instead: left out. `overlay_window_options()` takes no argument and `OverlayWindowDeps` has no `preload`; every other option (transparent, frameless, off the taskbar, no background throttling, ...) is kept.
