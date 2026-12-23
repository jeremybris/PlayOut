## Full V8 garbage collection on demand
- Original: upstream/src/main/full-gc.ts (`fullGc`)
- What it does: turns on V8's `--expose-gc` flag at run time and calls `gc()` to run a full collection of the main
  process's JavaScript heap, so the memory of caches that were just let go (the main window parked) goes back to the
  system promptly.
- Why it cannot be Rust: it drives V8's garbage collector. The Rust backend has no garbage-collected heap: a value's
  memory is freed the moment its owner is dropped, so there is no collection to trigger.
- What the Rust port does instead: `playout_core::full_gc::full_gc()` is kept with the same signature and returns
  `false` ("the runtime does not offer one"), the answer the original already gave on a runtime without `gc`.
  Callers treat it as best effort. (The UI's own JavaScript heap lives in the web view's process and is the web
  view's to collect.)

## Lazy `import('electron')` in the event broadcast
- Original: upstream/src/main/events.ts (`createRendererBroadcast`)
- What it does: loads the `electron` module only when the broadcast is created, so the event bus can be imported in
  unit tests that run without Electron.
- Why it cannot be Rust: Rust has no run-time module loading, and needs none here: the window system is behind the
  `Host` trait, which has a headless default.
- What the Rust port does instead: `create_renderer_broadcast` takes the host from `playout_core::host::host()` when
  it is called (still an `async fn`, as the original returned a Promise) and sends through
  `BrowserWindow::send_event`.
