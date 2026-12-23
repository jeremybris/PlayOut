## Untyped per-channel IPC dispatch (`ipcMain.handle`)
- Original: upstream/src/main/ipc/register.ts (`registerIpc`), upstream/src/main/ipc/register.test.ts
- What it does: registers one Electron `ipcMain.handle(channel, (event, ...args) => handler(...args))` per API
  method, so the renderer process can call the main process by channel name with JSON arguments.
- Why it cannot be Rust: it is Electron's process boundary. The Rust UI calls the typed `PlayOutApi` trait in the
  same process (PORTING.md host table: "`ipcMain.handle`, `contextBridge` -> none"), and a Rust handler cannot be
  called with a spread list of untyped arguments: each method has its own typed signature.
- What the Rust port does instead: replaced by `playout_core::ipc::register::IpcMain` (`register`, `channels`,
  `invoke`). Everything register.ts did beyond the plumbing is kept: one channel name per method
  (`ipc_channel(ApiMethod)`), the sender check (`sender_url`, `is_trusted_sender`, default `is_app_url`) that answers
  `Unauthorized` before the handler runs, and the logged, clean error message of a failed handler. An invoke names
  the method and passes the typed call as a closure (`ipc.invoke(&event, ApiMethod::GetSettings, |api| ...)`).
  `register_ipc(handlers, options)` registers on the program's `ipc_main()`.

## zod checks of values a typed parameter cannot hold
- Original: upstream/src/main/ipc/handlers.ts (every `z.<...>.parse(arg)` whose only job is the JavaScript type:
  `z.boolean()`, `z.enum(...)`, `.strict()` on argument objects, numbers that must be integers), and the test cases
  in upstream/src/main/ipc/*.test.ts that pass `42`, `null`, `undefined`, objects with extra keys or unknown enum
  strings to a handler
- What it does: refuses an argument of the wrong JavaScript type, an unknown enum string or an object with an
  unknown key before a service sees it.
- Why it cannot be Rust: `PlayOutApi`'s parameters are typed (`&str`, `bool`, `i64`, enums, structs). A value of the
  wrong type, an unknown enum string or an extra key cannot be passed to a handler at all, so there is nothing for
  the handler to refuse; such a value is refused where a call is decoded into the types (serde).
- What the Rust port does instead: every range, length and pattern check is kept on the typed value
  (`ipc/handlers/schemas.rs` and the checks in `ipc/handlers.rs`). The two exported schemas are kept whole over JSON
  (`parse_user_launch`, `parse_user_patch`), and `update_game` / `update_settings` / `set_metadata_edit` /
  `test_credentials` still pass the typed value through the full schema. The test cases with wrong-typed values are
  left out of the ported tests (each spot has a `PORT-NOTE`); where the type has a wire form, the test checks that
  serde refuses the value instead.
