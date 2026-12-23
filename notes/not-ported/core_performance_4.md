## The working-set trim's C# (TrimProcesses, Protected, ParsePids and their P/Invokes)
- Original: upstream/src/main/performance/memory/trim-cs.ts (`trimCSharpMembers()`)
- What it does: C# class members that open each process of a pid list, check it again by its creation time and image
  path, and trim its working set (K32EmptyWorkingSet). The same text is compiled into PlayOutMemory (PlayOut's own
  PowerShell worker) and into PlayOutPower.Mem (the elevated power helper), so the two tiers cannot drift apart.
- Why it cannot be Rust: it is not run by PlayOut's process. Windows PowerShell 5.1 compiles it with `Add-Type` inside
  the PowerShell worker, and inside the power helper, which runs as SYSTEM from a scheduled task as a PowerShell
  script. Both are C# 5 source handed to PowerShell as text; a Rust function cannot be compiled into either.
- What the Rust port does instead: kept as-is. `crates/playout-core/src/performance/memory/trim_cs.rs` builds the
  same C# text (verbatim, with the pid cap and the never-trim name lists filled in as before); the parsers of its
  answers (`parse_trim_counts`, `parse_elapsed_ms`) are Rust.

## The Power section's C# class and PowerShell scripts (PlayOut.PerfNative)
- Original: upstream/src/main/performance/native.ts (`PERF_NATIVE_INIT`, `PERF_READ_SCRIPT`, `OVERLAY_API_SCRIPT`,
  `CPU_SCRIPT`)
- What it does: a C# class compiled once per PowerShell worker (ATKACPI DSTS / DEVS for the ASUS firmware,
  PowerReadAC/DCValueIndex, the power mode overlays from the registry, PowerSetUserConfiguredAC/DCPowerMode) and the
  PowerShell one-liners that call it and read Win32_Processor.
- Why it cannot be Rust: the scripts are run by Windows PowerShell in the worker process (system/ps_worker), which is
  the seam the rest of the port keeps (PORTING.md: embedded PowerShell / C# stays verbatim and is run the same way).
- What the Rust port does instead: kept as-is. The texts are `&'static str` constants in
  `crates/playout-core/src/performance/native.rs` with the numbers of asus.rs and the GUIDs of powercfg.rs written
  out (native_tests.rs checks each against its constant); everything around them (parsing the answers, validation,
  the `PerfNative` trait) is Rust.
