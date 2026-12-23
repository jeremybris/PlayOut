## The mock's settings in `localStorage`
- Original: upstream/src/renderer/src/api/mock/index.ts (`loadSettings`, `saveSettings`, `MOCK_SETTINGS_KEY`)
- What it does: keeps the mock's settings in the browser's `localStorage`, so they survive a reload of the page.
- Why it cannot be Rust: `localStorage` belongs to the page, in the WebView's process, and the mock reads it
  synchronously while it is being created; from native code every read of the page is a message and an answer.
- What the Rust port does instead: the same key/value strings live in memory, one store per window
  (`local_storage_get`, `local_storage_set` in api/mock/mod.rs). Only the mock used it. The settings last as long as
  the window, not across app starts; the real app's settings are not affected (the core saves those).

## `openExternal` of the mock opening a browser tab
- Original: upstream/src/renderer/src/api/mock/index.ts (`openExternal`: `window.open(url, '_blank', ...)`)
- What it does: in the browser preview, a link opens in a new tab.
- Why it cannot be Rust: `window.open` is a function of the page and the preview is no longer a browser tab; the UI
  crate may not start programs itself (that is the core's `open_external`).
- What the Rust port does instead: what the original did where `window.open` did not exist: it logs
  `openExternal(<url>)`. The real app opens links through the core.
