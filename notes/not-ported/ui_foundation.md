## The page side of the DOM bridge stays JavaScript
- Original: upstream/src/renderer/src (every `ref.current.*`, `window.addEventListener`, `ResizeObserver`,
  `matchMedia`, `requestAnimationFrame`, `navigator.getGamepads()` call of the renderer)
- What it does: the React renderer ran inside the page, so it called the DOM directly.
- Why it cannot be Rust: the UI is now native Rust code (Dioxus desktop) and the DOM lives in the WebView's own
  process. The WebView executes only JavaScript, so the code that touches a DOM object has to be JavaScript; a Rust
  function cannot hold a reference to an element, an event or a `Gamepad`.
- What the Rust port does instead: one small script, `crates/playout-ui/src/dom_bridge.js` (about 400 lines,
  installed once per window), exposes a fixed set of operations; `playout_ui::dom` is the typed Rust API over it
  (element reads and writes, listeners, observers, frames, gamepads). UI code writes no JavaScript, except the
  marked `// DOM-JS:` scripts for DOM algorithms that must run in one page task (each listed by the batch that
  writes it).

## Synchronous DOM reads
- Original: upstream/src/renderer/src (`getBoundingClientRect()`, `offsetWidth`, `scrollTop`,
  `getComputedStyle()`, `document.activeElement`, `matchMedia().matches` read inline)
- What it does: reads layout in the middle of a function and uses the value on the next line.
- Why it cannot be Rust: the value is in another process; asking for it is a message and an answer. Blocking the UI
  thread on the answer would deadlock (the WebView needs that thread to deliver it).
- What the Rust port does instead: reads are `async` (`node.rect().await` -> `Option<DomRect>`), several reads and
  writes can be grouped in one `dom::Batch` that runs as one task in the page, and functions that returned a
  measurement became `async fn`. Events still get a synchronous answer where the page needs one
  (`dom::listen_sync` for `preventDefault()` / `stopPropagation()`).

## useLayoutEffect's "before the browser paints" guarantee
- Original: upstream/src/renderer/src (28 `useLayoutEffect` call sites: measure, then position or resize)
- What it does: React runs the effect after the DOM is updated and before the frame is painted, so a measured
  correction is never visible as a jump.
- Why it cannot be Rust: Dioxus desktop sends the DOM edits to the WebView and runs effects afterwards from the
  native side; the page is free to paint between the two, and a native-side effect cannot hold the frame back.
- What the Rust port does instead: `react::use_layout_effect_with` keeps the contract except for the paint timing
  (it runs after the edits are in the page). Where a wrong first frame would be visible, the port measures and
  writes in one `dom::Batch` (no paint in between) and keeps the element invisible until it is measured;
  UI_PORTING.md section 4.5.

## `event.target` / `event.currentTarget` objects in element handlers
- Original: upstream/src/renderer/src (handlers that compare or dereference the event's target element)
- What it does: gives the handler the DOM element the event happened on.
- Why it cannot be Rust: a Dioxus desktop handler receives the event's serialized data; the element object exists
  only in the page.
- What the Rust port does instead: `dom::listen` / `dom::listen_sync` deliver a description of the target
  (`DomTarget`: tag, editable, class, the closest `data-ref` and `data-focus-key`, and a `NodeRef` to act on it) and
  `current_is_target`; `ListenOptions::SELF_ONLY` replaces `if (event.target !== event.currentTarget) return`.

## Content-Security-Policy meta tag of index.html
- Original: upstream/src/renderer/index.html (`<meta http-equiv="Content-Security-Policy" ...>`)
- What it does: forbids inline scripts and remote scripts in the Electron renderer.
- Why it cannot be Rust: Dioxus desktop drives the page by injecting and evaluating inline scripts (its interpreter,
  the DOM bridge); `script-src 'self'` would block the UI itself.
- What the Rust port does instead: the page (`styles::index_html`) keeps the rest of index.html (`lang`,
  `color-scheme`, `#root`) without the CSP tag. The page loads no remote content of its own: its scripts are the
  embedded ones, navigation away from the page is the binary's to refuse (`Config::with_navigation_handler`).

## Vite's asset pipeline (`import './x.css'`, `import.meta.glob`)
- Original: upstream/src/renderer/src (CSS imports in main.tsx and the screens, `import.meta.glob` in
  lib/consoleIcons.ts and the other picture tables), upstream/electron.vite.config.ts
- What it does: the bundler collects the stylesheets and pictures at build time and rewrites the imports into URLs.
- Why it cannot be Rust: it is a build-time feature of a JavaScript bundler.
- What the Rust port does instead: the stylesheets are embedded with `include_str!` in the bundle's load order
  (`playout_ui::styles::STYLESHEETS`) and written into the page's `<head>`; the pictures are embedded with
  `include_dir!` and served to the page from memory (`playout_ui::assets`: `glob`, `asset_url`).
