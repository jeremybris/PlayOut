## The focus engine's layout measurement stays JavaScript
- Original: node_modules/@noriginmedia/norigin-spatial-navigation-core 4.2.0, `measureLayout.ts` (`getRect`,
  `measureLayout`) and `adapter/getboundingclientrect.ts`, used by every `setFocus` / `navigateByDirection` of the
  renderer through upstream/src/renderer/src/input/focus.ts
- What it does: reads `offsetLeft` / `offsetTop` / `offsetWidth` / `offsetHeight` of a focusable's element and of
  every `offsetParent` above it (minus their scroll offsets) to get its position in the page; or, with the
  deprecated `useGetBoundingClientRect` option, `getBoundingClientRect()`.
- Why it cannot be Rust: the elements live in the WebView; Rust cannot read a DOM property. The walk up the
  `offsetParent` chain is a loop of reads that must see one state of the page, so it cannot be split into separate
  typed `dom` reads either.
- What the Rust port does instead: one `// DOM-JS:` script, `MEASURE_LAYOUTS_JS` in
  `crates/playout-ui/src/spatial/adapter.rs` (a transliteration of those functions that takes a list of elements
  and answers a list of rectangles plus `window.innerWidth`), run through `dom::js`. Everything that uses the
  numbers (which sibling lies in a direction, the distance priorities, the child nearest the origin) is Rust in
  `spatial/geometry.rs`, with unit tests. The engine reaches the page only through the `LayoutAdapter` trait, so a
  test or another host supplies its own measurements.

## The document order of the focusables is asked of the page
- Original: norigin-spatial-navigation-react 3.3.0, `useFocusable.ts` (each component registers in a mount effect;
  React runs those in tree order, and equally good candidates resolve to the one registered first)
- What it does: makes the first of several equal candidates in the document win.
- Why it cannot be Rust: Dioxus renders the components inside one element last to first and runs effects by depth and
  scope id, and gives a component no way to learn its place in the tree; the elements themselves live in the WebView.
- What the Rust port does instead: a second `// DOM-JS:` script, `DOCUMENT_ORDER_JS` in
  `crates/playout-ui/src/spatial/adapter.rs`, answers where the elements stand; the sorting is Rust in
  `spatial/service.rs`. A component inserted later takes its place in the document, where the original kept it last.

## Focus changes are no longer finished within microtasks
- Original: norigin-spatial-navigation-core 4.2.0, `SpatialNavigation.ts` (`setFocus`, `smartNavigate`,
  `getNextFocusKey` are `async` but only await promises that are already resolved); relied on by
  upstream/src/renderer/src/input/keyboard.ts (`leaveEditable`: "Navigation resolves in microtasks", checked in a
  `setTimeout(.., 0)`)
- What it does: because measuring the DOM was synchronous, a navigation was complete before the next macrotask.
- Why it cannot be Rust: a measurement is a message to the WebView and its answer; the UI thread cannot block on
  it (the WebView needs that thread to deliver the answer), so a navigation that measures spans several turns of
  the event loop.
- What the Rust port does instead: the engine's operations are futures that the window's task queue drives.
  `spatial::idle()` completes when every requested focus change has been made and its `on_focus` / `on_blur`
  handlers have run; code that looked at the outcome "one tick later" awaits it. Measurements are batched (one
  request per navigation level, one for all components that registered in the same pass, one per group of
  `on_focus` / `on_blur` reports) to keep the delay to a few milliseconds.

## Norigin's VisualDebugger
- Original: norigin-spatial-navigation-core 4.2.0, `VisualDebugger.ts` (enabled by `init({ visualDebug: true })`;
  the renderer passes `visualDebug: false` in upstream/src/renderer/src/input/focus.ts)
- What it does: draws every focusable's rectangle and the corner points of the last navigation on two full-screen
  `<canvas>` elements, redrawn every animation frame.
- Why it cannot be Rust: it is drawing with the page's 2D canvas API; only a script in the page can do that, and
  the renderer never turns it on.
- What the Rust port does instead: `InitConfig::visual_debug` is accepted and ignored with a warning in the log.
  `InitConfig::debug` works: the engine's decisions are logged with `tracing::debug!` (target `playout:spatial`).

## `KeyboardEvent.keyCode` in the engine's key map
- Original: norigin-spatial-navigation-core 4.2.0, `adapter/web.ts` (`getKeyCode(event)` =
  `event.keyCode || event.code || event.key`) and `DEFAULT_KEY_MAP` (`left: [37, 'ArrowLeft']`, ...)
- What it does: matches a key event against the key map by the browser's legacy numeric `keyCode` first.
- Why it cannot be Rust: key events reach Rust as `dom::DomEvent`, which carries `key` and `code` but not the
  deprecated `keyCode`; the number exists only on the event object in the page.
- What the Rust port does instead: `spatial::adapter::legacy_key_code` derives the legacy code from `key` / `code`
  for the keys whose code does not depend on the keyboard layout (arrows, Enter, Escape, Space, Tab, editing and
  navigation keys, letters, digits, the numeric pad, F1-F24). A numeric key map entry (`"37"`) is compared with
  that; a text entry is compared with `code` and `key` (always, where the original only did so when the browser
  reported no `keyCode`). The renderer is not affected: input/focus.ts unbinds all five keys and drives the engine
  from its own input layer.

## The DOM event in focus details, and `extraProps`
- Original: norigin-spatial-navigation-core 4.2.0 (`FocusDetails { event?, nativeEvent?, [key]: any }`, passed to
  `onFocus` / `onBlur`) and norigin-spatial-navigation-react 3.3.0 (`extraProps`, handed back to every handler)
- What it does: the engine's own key listener put the `KeyboardEvent` into the focus details of the navigation it
  caused; `useFocusable({ extraProps })` passed an arbitrary object through to the callbacks.
- Why it cannot be Rust: a DOM event object cannot leave the page, and an untyped bag of values has no Rust type.
  The renderer uses neither (its only focus detail is `{ source: 'mouse' }`).
- What the Rust port does instead: `FocusDetails { source: Option<String> }`; handlers are closures that capture
  what they need and take one argument less (`on_enter_press(details)` for `onEnterPress(extraProps, details)`).

## Custom JavaScript layout adapters and distance functions
- Original: norigin-spatial-navigation-core 4.2.0, `init({ layoutAdapter, customDistanceCalculationFunction })`
- What it does: lets an application pass a JavaScript class that replaces how the engine measures, focuses and
  listens, or a function that replaces the distance between two elements.
- Why it cannot be Rust: they are JavaScript values created by the application; none exists in this application.
- What the Rust port does instead: the same extension points as Rust types: the `spatial::LayoutAdapter` trait and
  `spatial::DistanceCalculationFunction`, passed through `spatial::init_with(config, InitExtras { .. })`. A
  `next_focus_resolver` gets and answers focus keys (with each sibling's layout) instead of component records.
