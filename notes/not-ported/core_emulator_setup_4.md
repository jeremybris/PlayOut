## Logger-spy assertions of the preset tests
- Original: upstream/src/main/emulator-setup/presets/model2.test.ts, pcsx2.test.ts (and the spied `log` of test-helpers.ts)
- What it does: three assertions ask a `vi.fn()` logger whether `log.warn` was called (model2: once called, once not called; pcsx2: called for a PCSX2.ini without SettingsVersion).
- Why it cannot be Rust: `playout_core::logger::Logger` is a concrete type writing to `tracing`, not an injectable interface, so a test cannot observe its calls without changing a module another batch owns.
- What the Rust port does instead: left out; every file-level effect those tests check (what was and was not written) is asserted.

## PowerShell / C# SDL controller probe
- Original: upstream/src/main/emulator-setup/presets/sdl-pads.ts (`sdlPadsScript`)
- What it does: a PowerShell script that compiles a C# P/Invoke class against the emulator's own SDL2.dll and prints the connected game controllers as JSON.
- Why it cannot be Rust: it must load Ryujinx's SDL2.dll inside a separate 64-bit process with Ryujinx's hints so the GUIDs match; the script is run by Windows PowerShell, as PORTING.md says to keep such snippets.
- What the Rust port does instead: kept as-is (the script text is generated verbatim by `sdl_pads_script` and run through the runner).
