## The `child.unref()` call and its test assertion
- Original: upstream/src/main/launcher/launcher.ts (`spawnDetached`), upstream/src/main/launcher/launcher.test.ts
  (`expect(child?.unrefCalls).toBe(1)` in "spawns executables detached, unref()s them and hands the child to the
  tracker")
- What it does: Node keeps its event loop alive for as long as a spawned child's handle is referenced; `unref()`
  drops that reference so a running game never keeps PlayOut from quitting. The test counts the call.
- Why it cannot be Rust: there is nothing to un-reference. A process started with `std::process` / `tokio::process`
  (or `CreateProcessW`) holds no reference that keeps the parent's runtime alive, so the call has no counterpart and
  the count has nothing to count.
- What the Rust port does instead: left out. The game is still started detached with its streams ignored, and the
  rest of that test (spawn options, the child handed to the tracker, the hand-off folder) is ported.
