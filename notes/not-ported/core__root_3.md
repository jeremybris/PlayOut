## Loading the UI from the Vite dev server
- Original: upstream/src/main/window.ts (`loadApp`: `is.dev && process.env['ELECTRON_RENDERER_URL']` -> `win.loadURL(devServerUrl + query)`)
- What it does: in development, the main window loads the renderer from electron-vite's dev server (hot reload) instead of the built index.html.
- Why it cannot be Rust: there is no dev server and no separate renderer bundle; the Dioxus UI is compiled into the program, so there is no URL to load.
- What the Rust port does instead: left out. `crates/playout-core/src/window.rs` always loads `WindowContent::App { query }` through the Host (marked with a PORT-NOTE at `load_app`).

## electron-log's transports and line layout
- Original: upstream/src/main/logger.ts (`log.initialize()`, `log.transports.console/file`, the custom `disk` transport reusing the file transport's `format`, `inspectOptions` and `transforms`)
- What it does: configures the electron-log library: its console and file transports, and a transport that runs electron-log's own formatting transforms before handing the text to the app's file sink.
- Why it cannot be Rust: electron-log is a Node library with no Rust counterpart; its transform pipeline (object inspection) is internal to it.
- What the Rust port does instead: replaced by a `tracing` subscriber in `crates/playout-core/src/logger.rs` that writes electron-log's `[time] [level] (scope) text` line, scope column padded, to the console and, through the ported `log_file_sink`, to `<userData>/logs/main.log`; warnings and errors are mirrored as before. Only events whose target starts with `playout` are logged.
