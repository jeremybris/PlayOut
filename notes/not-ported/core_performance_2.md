## The elevated power helper's C# (namespace PlayOutPower)
- Original: upstream/src/main/performance/helper/csharp.ts (`helperCSharp()`)
- What it does: the whole power helper: Intel RAPL and AMD SMU power limits through PawnIO, frame rates from its own
  pinned PresentMon, RivaTuner per-program profiles, the memory cleanup, and the named pipe that serves them.
- Why it cannot be Rust: it is not run by PlayOut's process. helper.ps1, run as SYSTEM from a scheduled task, hands it
  to Windows PowerShell 5.1 as text, which compiles it with `Add-Type` (C# 5).
- What the Rust port does instead: kept as-is. `crates/playout-core/src/performance/helper/csharp.rs` builds the same
  C# text, with the same constants filled in; helper_csharp_tests.rs compiles it and compares it with msr.rs, smu.rs,
  presentmon.rs and rtss/ini.rs.
