## staleStandIns answer cache keyed by array identity (WeakMap)
- Original: upstream/src/shared/recomp-play.ts (`staleCache`, used by `staleStandIns`)
- What it does: remembers the answer for each `games` array object in a `WeakMap`, so the renderer asking again with the very same array (every render) gets the stored set; the entry goes away when the array is garbage-collected.
- Why it cannot be Rust: a `WeakMap` keys on the identity of a garbage-collected object. A Rust slice has no such identity (an address can be reused by different data once the first is freed) and no collector to drop the entry, so the cache cannot be kept safely inside the function.
- What the Rust port does instead: left out. `playout_shared::recomp_play::stale_stand_ins` works the answer out on every call (one pass over the games, same result); a caller that asks repeatedly memoizes it itself (`use_memo` in the UI).
