## `unref()` on the sleep helper process
- Original: `src/main/system/power.ts` (`startSleep`) and the `unrefs` count in `src/main/system/power.test.ts` ("reports an immediate non-zero exit with its stderr, so powerAction still fails").
- What it does: tells Node's event loop that the running helper process and its error pipe must not keep PlayOut alive once everything else has ended.
- Why it cannot be Rust: there is no event loop that counts open handles; a Rust program ends when `main` returns, whatever child processes still run.
- What the Rust port does instead: the helper is started without `kill_on_drop`, so neither the end of `start_sleep` nor PlayOut's own exit stops it. The test keeps its other assertions; the one that counted `unref` calls has no counterpart.
