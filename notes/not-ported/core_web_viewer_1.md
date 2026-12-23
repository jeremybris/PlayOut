## The isolated world of the web viewer's scroll script
- Original: upstream/src/main/web-viewer/viewer.ts (`SCROLL_WORLD`, `executeJavaScriptInIsolatedWorld`)
- What it does: runs `window.scrollBy(...)` in a JavaScript world of its own, so the page's scripts can neither see nor replace it.
- Why it cannot be Rust: isolated worlds are a Chromium feature Electron exposed; a system web view runs scripts in the page's own world, and `Host::execute_javascript` has no world to choose.
- What the Rust port does instead: runs the same script in the page's world. It holds one clamped whole number and its answer is ignored, so a page that replaced `scrollBy` learns the scroll step and can at most not scroll.

## The Electron-only web preferences of the web viewer's page
- Original: upstream/src/main/web-viewer/viewer.ts (`realElectron().createView`)
- What it does: sets `sandbox`, `contextIsolation`, `nodeIntegration`, `nodeIntegrationInSubFrames`, `webSecurity`, `allowRunningInsecureContent`, `webviewTag` and `safeDialogs` on the page.
- Why it cannot be Rust: they switch Node, Electron's bridge and Chromium settings on or off; a web view page has no Node and no bridge (`host.rs`: these preferences have no counterpart).
- What the Rust port does instead: left out. The partition, no spell checker, no devtools, refused permissions and devices, and cancelled downloads are kept (`WebPreferences`).
