## The touch watcher's C#
- Original: upstream/src/main/touch-swipe/script.ts (`TOUCH_SWIPE_CS`)
- What it does: C# compiled with Add-Type in a dedicated powershell.exe that watches touchscreens (HID raw input, with
  a low-level mouse hook as the fallback) and writes a line for each touch that starts in the left half of a monitor
  over the foreground program.
- Why it cannot be Rust: it is the program of a separate powershell.exe process that Windows compiles and runs; the
  process boundary (a slow or crashing input hook never touches PlayOut itself) and its line protocol are the design
  being ported, and the rules of this port keep embedded PowerShell and C# verbatim.
- What the Rust port does instead: kept as-is in `crates/playout-core/src/touch_swipe/script.rs`, pinned to the
  original's text by a hash; `touch_swipe_script` builds the same script around it, and `watcher.rs` and `gesture.rs`
  (Rust) start the process, parse its lines, recognise the swipe and restart it.

## A test input that the Rust types rule out
- Original: upstream/src/main/touch-swipe/touch-swipe.test.ts ('starts strokes only over the foreground program, never
  over PlayOut')
- What it does: among others, passes `NaN` as PlayOut's process id and expects 0 in the script.
- Why it cannot be Rust: the process id is an `i64`, which has no `NaN`.
- What the Rust port does instead: the check on the id is kept and tested with -5 and with a number past the safe
  integers.
