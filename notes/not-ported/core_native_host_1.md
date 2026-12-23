## The native host's C# classes and PowerShell scripts
- Original: upstream/src/main/native-host/native-cs.ts (`NATIVE_CS`, `RTSS_CS`, `RTSS_INIT`, `MEDIA_INIT`,
  `MEMORY_CS`, `MEMORY_INIT`, `NATIVE_INIT`, `MEDIA_SESSION_SCRIPT`, `mediaControlScript`)
- What it does: C# compiled by Windows PowerShell 5.1 with Add-Type inside PlayOut's PowerShell worker (the classes
  PlayOutNative: foreground window, focus, display modes, pausing a process; PlayOutRtss: RivaTuner's shared memory;
  PlayOutHdr: Windows HDR state; PlayOutMemory: working-set trim), plus the PowerShell that sets up WinRT's media
  session manager and reads or controls the current media session.
- Why it cannot be Rust: it is source text for another runtime. The worker protocol (system/ps_worker.rs) runs
  script text in a powershell.exe process, and the rules of this port keep embedded PowerShell and C# verbatim and
  run the same way. The same C# members are also compiled by the elevated power helper, so both tiers must keep
  compiling one source.
- What the Rust port does instead: kept as-is. `crates/playout-core/src/native_host/native_cs.rs` holds the strings
  byte for byte (generated from the strings the TypeScript evaluates to, with tests pinning their lengths and joints);
  everything around them (building the calls, validating what reaches a script, parsing the answers) is Rust in
  `native_ops.rs`.

## The controller reader's C# poller
- Original: upstream/src/main/native-host/pad-script.ts (`PAD_READER_CS`)
- What it does: C# compiled with Add-Type in a dedicated powershell.exe that polls XInput (ordinal 100, for the
  Guide button) and SDL2 controllers and writes one JSON line per change; it can also close Xbox Game Bar.
- Why it cannot be Rust: it is the program of a separate powershell.exe process that Windows compiles and runs; the
  reader's process boundary, its stdin/stdout protocol and its restart handling are the design being ported, and the
  embedded script is to stay verbatim.
- What the Rust port does instead: kept as-is in `crates/playout-core/src/native_host/pad_script.rs`;
  `pad_reader_script` builds the same script around it and `pad_reader.rs` (Rust) starts the process, parses its
  lines and restarts it.

## Test inputs that the Rust types rule out
- Original: upstream/src/main/native-host/native-ops.test.ts ('trims working sets through PlayOutMemory with literal
  pids only', 'builds the expected calls and validates input before any script runs')
- What it does: passes values of the wrong JavaScript type to check they never reach a script: pids of `12.5`, `NaN`
  and a string, a "created before" time of `1.5`, `NaN`, `Infinity` and a string, a display width of `1.5`.
- Why it cannot be Rust: pids and times are `i64` and a display mode's width and height are `i64`
  (`playout_shared::overlay::DisplayMode`), so those values cannot be written at all; the compiler refuses what the
  run-time check refused.
- What the Rust port does instead: the checks that still mean something are kept and tested (pids of 4, 0, -1, 2^31
  and a list that is too long; times of 0, -5 and one past the safe integers; a refresh rate of 1.5 and a width of 0).
