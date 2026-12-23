// A full garbage collection of the main process, on demand (the main window parked: window_park.rs). In the
// original this was a full V8 collection: V8 runs one by itself only under memory pressure, and after the caches
// are let go it returned their pages promptly.
//
// NOT-PORTED: V8's garbage collector (`v8.setFlagsFromString('--expose-gc')` + `vm.runInNewContext('gc')`). The Rust
// backend has no garbage-collected heap: memory is freed at the moment its owner is dropped, so once the caches are
// let go there is nothing left to collect. See notes/not-ported/core__root_1.md.

/// Run a full collection; false when the runtime does not offer one. Never fails.
///
/// Always false here: the runtime (Rust) has no collector to run, which is the answer the original gave on a runtime
/// without `gc`. Callers treat it as best effort and need no change.
pub fn full_gc() -> bool {
    false
}
