# PlayOut → Rust: porting rules

This workspace is a Rust port of PlayOut (Electron + React + TypeScript). The original source is in `upstream/`
(read-only reference, never edit it). Every agent working here follows these rules so that modules written at the
same time by different agents fit together without talking to each other.

## Layout

| Original                 | Rust                                   | Notes                                              |
| ------------------------ | -------------------------------------- | -------------------------------------------------- |
| `upstream/src/shared/**` | `crates/playout-shared/src/**`         | types, API contract, pure logic, i18n              |
| `upstream/src/main/**`   | `crates/playout-core/src/**`           | the Electron main process: all backend logic       |
| `upstream/src/renderer/src/**` | `crates/playout-ui/src/**`       | the React UI, ported to Dioxus 0.7 (desktop)       |
| `upstream/src/preload`   | (none)                                 | no IPC bridge: the UI calls the API trait directly |
| entry point              | `crates/playout/src/main.rs`           | binary: implements `Host`, opens windows           |

Non-TypeScript files that sat next to the source (css, png, json locales, ...) were copied to `crates/<crate>/assets/`
with their original relative path. `resources/` is the original `resources/` folder.

`manifest/batches.json` lists every original file with the Rust file it maps to. **One Rust file per TypeScript
file**, already created as a stub containing `// PORT-PENDING: <ts path>`. Fill the stub in; remove the PORT-PENDING
line when the file is fully ported.

### Path mapping (deterministic, so you can predict where anything lives)

- Directory and file names become snake_case: `emulator-setup/` → `emulator_setup/`, `GameDetail/` → `game_detail/`,
  `streaming-service.ts` → `streaming_service.rs`, `FiltersPill.tsx` → `filters_pill.rs`, `a.b.ts` → `a_b.rs`.
  A name that is a Rust keyword gets a trailing underscore (`match.ts` → `match_.rs`).
- `dir/index.ts` → `dir/mod.rs`. `src/main/index.ts` → `playout_core::main_process`. `renderer/src/main.tsx` →
  `playout_ui::entry`. `App.tsx` → `playout_ui::app`.
- `foo.test.ts` → `foo_tests.rs`, a sibling module declared `#[cfg(test)] mod foo_tests;` (already declared).
- Module declarations are generated (the `// <generated-mods>` block in `lib.rs` / `mod.rs`). Keep that block. If you
  split a big file into submodules, add your own `mod` lines *outside* the block, and re-export so the public path
  `crate::<dir>::<file>::<item>` still works.
- When in doubt about where something is, look it up in `manifest/batches.json`, or read the Rust file if it is
  already ported. **Always prefer what is actually in the Rust file over a prediction.**

### Name mapping

- Functions, methods, variables, fields: `camelCase` → `snake_case` (`getGameDetails` → `get_game_details`,
  `parseACF` → `parse_acf`, `toURL` → `to_url`, `isHDR` → `is_hdr`: an acronym is one word).
- Types, interfaces, classes, enums: same `PascalCase` name. Constants: same `SCREAMING_SNAKE_CASE` name.
- A TS `export default` gets the name the file is imported under most often.
- A TS class → a `struct` with an `impl`; its constructor → `pub fn new(...)`. A TS factory `createFoo(deps)`
  returning an object of closures → `pub struct Foo` + `pub fn create_foo(deps) -> Foo` with methods.
- Keep every exported item exported (`pub`), with the same parameters in the same order. Optional parameters become
  `Option<T>`; an options-object parameter becomes a struct named as in TS (or `<FnName>Options` if TS has it inline)
  deriving `Default`.

## Type mapping

| TypeScript                         | Rust                                                                           |
| ---------------------------------- | ------------------------------------------------------------------------------ |
| `string`                           | `String` (params: `&str`)                                                      |
| `number`                           | `f64`, or `i64`/`u64`/`u32`/`usize` when it is clearly an integer (ids, counts, bytes, ms timestamps = `i64`) |
| `boolean`                          | `bool`                                                                         |
| `T \| null`, `T \| undefined`, `x?: T` | `Option<T>`; on structs add `#[serde(default, skip_serializing_if = "Option::is_none")]` |
| `T[]`, `readonly T[]`              | `Vec<T>` (params: `&[T]`)                                                      |
| `Record<string, T>`, `Map<string, T>` | `IndexMap<String, T>` when order can matter (anything serialized), else `HashMap` |
| `Set<T>`                           | `HashSet<T>` / `IndexSet<T>`                                                   |
| string-literal union `'a' \| 'b'`  | `enum` + `#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]` with `#[serde(rename = "...")]` giving the exact original strings; also implement `as_str()` and `FromStr` |
| discriminated union                | `enum` with `#[serde(tag = "<the discriminant field>")]`                       |
| `unknown`, `any`, free-form JSON   | `serde_json::Value`                                                            |
| `Buffer`, `Uint8Array`             | `Vec<u8>` / `&[u8]`                                                            |
| `Date`                             | `chrono::DateTime<Utc>`; epoch-millisecond numbers stay `i64`                  |
| `Promise<T>`                       | `async fn ... -> T` (or `Result<T>`, see Errors)                               |
| `AbortSignal`                      | `tokio_util::sync::CancellationToken`                                          |
| callback `(x) => void`             | `impl Fn(X) + Send + Sync` / `Arc<dyn Fn(X) + Send + Sync>` when stored        |
| interface used as a data record    | `struct` with `#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]` and `#[serde(rename_all = "camelCase")]` |
| interface used as a service / dependency seam | `trait` (with `#[async_trait]` if it has async methods), object-safe, `Send + Sync` |

**On-disk and wire formats must not change.** `library.json`, `settings.json`, `sessions.json`, network payloads,
pipe protocols and so on must stay byte-compatible with the TypeScript version: keep the original JSON field names
(`rename_all = "camelCase"` or explicit `rename`), keep unknown fields where the TS code keeps them
(`#[serde(flatten)] extra: IndexMap<String, Value>`), keep key order (`serde_json` is built with `preserve_order`).

`zod` schemas → serde structs plus an explicit `parse_*`/`validate_*` function with the same leniency (zod `.catch()`,
`.default()`, `.optional()` → `#[serde(default)]` or a hand-written lenient reader over `serde_json::Value`).
Where zod silently drops bad entries, drop them the same way.

## Runtime mapping

| Node / Electron / npm                   | Rust                                                                      |
| --------------------------------------- | ------------------------------------------------------------------------- |
| async/await, timers                     | `tokio` (`tokio::time::sleep`, `interval`, `timeout`); fake timers in tests → `#[tokio::test(start_paused = true)]` |
| `fs`, `fs/promises`, `path`             | `std::fs` / `tokio::fs`, `std::path::{Path, PathBuf}`. Paths are `PathBuf`/`&Path`; keep a `String` only where the TS value is persisted or compared as text |
| `child_process` (`spawn`, `execFile`)   | `tokio::process::Command` (on Windows set `creation_flags(CREATE_NO_WINDOW)` where TS used `windowsHide`) |
| `fetch`, `https`, `net.request`         | `reqwest` (rustls). One shared client: see `playout_core::util` once ported |
| `crypto`                                | `sha1`, `sha2`, `md-5`, `hmac`, `rand`, `uuid`; `randomBytes` → `rand`    |
| `zlib`                                  | `flate2`; zip → `zip`; tar → `tar`                                        |
| `fast-xml-parser`                       | `quick-xml`                                                               |
| `@node-steam/vdf`                       | hand-written parser in `playout_core::util` (keep the same output shape)  |
| `protobufjs`                            | `prost` (hand-written `#[derive(prost::Message)]` structs)                |
| `node:sqlite`                           | `rusqlite` (bundled)                                                      |
| `selfsigned`, `tls`                     | `rcgen`, `rustls` / `tokio-rustls`                                        |
| `dgram`, `net`, `http` servers          | `tokio::net`, `hyper`/`axum` if a real HTTP server is needed              |
| `electron-log`                          | `tracing` macros (`info!`, `warn!`, `error!`); `logger.rs` owns the sink  |
| `console.log/warn/error`                | `tracing::{info, warn, error}`                                            |
| module-level mutable state              | `static X: LazyLock<Mutex<..>>` (`parking_lot::Mutex` for sync, `tokio::sync::Mutex` only when held across `.await`) |
| singletons created in `index.ts`        | fields of the app context built in `main_process.rs`, passed as `Arc<..>` |
| Electron `app`, `shell`, `dialog`, `screen`, `BrowserWindow`, `Tray`, `Menu`, `session`, `protocol`, `clipboard`, `powerMonitor`, `autoUpdater` | **never used directly in `playout-core`**: go through the `playout_core::host::Host` trait (`crates/playout-core/src/host.rs`), which the binary crate implements. Read `host.rs` before porting anything that touched Electron. If the method you need is missing, add it to the trait with a doc comment (additive edit) |
| PowerShell / C# / batch snippets embedded as strings | keep the script text **verbatim** and run it the same way (it is Windows running it, not Node). Do not rewrite it in Rust unless it is trivial |
| `process.platform === 'win32'`          | `cfg!(windows)` for run-time branches that must still compile everywhere; `#[cfg(windows)]` only around code that uses Windows-only crates |

You may add a dependency: add it to `[workspace.dependencies]` in the root `Cargo.toml` and to your crate's
`Cargo.toml` with the **Edit** tool (small, additive edits; other agents edit these files too, so never rewrite them
whole). Prefer what is already listed.

## Errors

- A function that can throw → `anyhow::Result<T>`. A function that never throws (the TS catches everything and
  returns a fallback) → plain `T`, with the same fallback.
- A TS error class, or errors that callers tell apart (`err.code === ...`, `instanceof`) → a `thiserror` enum with the
  same name, still convertible into `anyhow::Error`.
- `try { ... } catch { /* ignore */ }` → `let _ = ...;` or `if let Err(e) = ... { warn!(...) }`, matching what the TS
  did (silent stays silent).
- User-facing message strings are part of behaviour: keep them, and keep them going through i18n where TS did.
- Never `unwrap()`/`expect()` on anything that depends on outside input (files, network, the registry, user data).

## The API contract (`playout_shared::api`)

- `PlayOutApi` (TS interface in `shared/api.ts`) → `#[async_trait] pub trait PlayOutApi: Send + Sync`. Each TS method
  becomes `async fn snake_case_name(&self, <same args>) -> ApiResult<T>` where
  `pub type ApiResult<T> = Result<T, ApiError>` (both in `playout_shared::api`; `ApiError` carries a message and
  converts from `anyhow::Error`).
- Events: `PlayOutEvents` (TS map of event name → payload) → `pub enum PlayOutEvent` in `playout_shared::types`, one
  variant per event, variant name = the event name in PascalCase (`'library:changed'` → `LibraryChanged`), carrying
  the payload; `PlayOutEventName` → a field-less enum with the same variants, `as_str()` giving the original name, and
  `PlayOutEvent::name()`. `api.on(event, cb)` → `fn on(&self, listener: EventListener) -> Unsubscribe` and helpers.
- `playout-core` implements the trait in `ipc/` (the TS `ipc/handlers.ts` port). `playout-ui` only ever talks to
  `Arc<dyn PlayOutApi>`; it does not depend on `playout-core`.

## UI (`playout-ui`, Dioxus 0.7)

Read `crates/playout-ui/UI_PORTING.md` (written by the UI foundation work) before porting any `.tsx`. In short:
React function component → `#[component] pub fn Name(...) -> Element` with `rsx!`; `useState` → `use_signal`;
`useEffect` → `use_effect` / `use_future` / `use_resource`; `useMemo` → `use_memo`; context → `use_context`;
zustand stores → the store types in `state/`; class names and DOM structure stay **identical** so the copied CSS
(`crates/playout-ui/assets/**.css`) keeps working unchanged.

## Tests

Port every test in the `.test.ts` file to the matching `_tests.rs` (`#[test]` / `#[tokio::test]`), same test names
(snake_cased), same inputs and expectations. Temp dirs → `tempfile`. Mocks (`vi.fn`, `vi.mock`) → the trait/closure
seam the Rust code exposes; if the TS test mocks a module, give the Rust code a seam that lets the test do the same.
A test that can only run inside Electron or a browser DOM: port what is testable and list the rest in your
not-ported notes. Do not weaken an assertion to make a test pass: fix the code.

## Quality bar

- This is a real port, not a sketch. **No `todo!()`, `unimplemented!()`, empty function bodies, "simplified" logic or
  dropped branches.** Port every function, every branch, every constant table, every regex (translate JS regex
  syntax to the `regex` crate; use `fancy-regex` when it needs look-around or back-references).
- JavaScript semantics that differ must be reproduced where behaviour depends on them: string length and indexing are
  UTF-16 in JS; `localeCompare`/`toLowerCase` rules; `Number()` / `parseInt` leniency; `Array.sort` stability;
  `JSON.stringify` skipping `undefined`; object key order; integer vs float division; `||` vs `??`.
- Comments that explain *why* carry over (shortened is fine). Keep the doc comment of every exported item.
- Improvements are welcome when they are safe: stronger types, removing dead code, fixing an obvious bug (leave a
  `// PORT-NOTE:` comment saying what changed and why). Never change behaviour silently.
- Each file must at least parse: run `rustfmt --edition 2021 --check <file>` (a parse error fails it; formatting
  differences do not matter, or just run `rustfmt --edition 2021 <file>` to format it).

## What cannot be ported

If something truly has no Rust equivalent, or must stay in another language (HLSL shader, PowerShell run by Windows,
a Chromium-only feature, a Java Android shell, ...): port everything around it, mark the spot with
`// NOT-PORTED: <reason>`, and add an entry to `notes/not-ported/<your batch id with ':' and '/' replaced by '_'>.md`:

```
## <short title>
- Original: <upstream path(s)>
- What it does: <one or two sentences>
- Why it cannot be Rust: <the concrete reason>
- What the Rust port does instead: <kept as-is / replaced by X / left out>
```

"It is a lot of work" is not a reason. Only list what you actually could not port.

## Working alongside other agents

- You own the Rust files of your batch. Write only those, plus: additive `Edit`s to `Cargo.toml` files, to
  `host.rs` (new trait methods), and your own notes file.
- Other modules are being written at the same time. Call them by the names these rules predict; if the Rust file is
  already ported, use what is really there.
- The scratchpad folder is shared by every agent. Put all your temporary files, logs and test crates in one subfolder named after your batch id (`:` and `/` as `-`, e.g. `core-services-2`), never directly in the scratchpad or under a generic name (`iso`, `check.txt`). Never delete or overwrite a scratch file you did not create.
- Never start `playout.exe` directly: a normal start changes the user's PC (folders in Documents, a listening port, a firewall prompt). Use only `node tools/run-mock.js`. Never run a downloaded or original helper program against a path outside your own scratch folder.
- Do not run `cargo clean`. `cargo check`/`cargo test` share one target directory and take a lock: run them sparingly
  and with `-p <crate>`.
