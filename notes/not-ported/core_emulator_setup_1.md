## Logger call assertions in the configure tests
- Original: upstream/src/main/emulator-setup/configure.test.ts (`expect(log.info).toHaveBeenCalledWith(/not pure ASCII/)`, `expect(warn).toHaveBeenCalledWith(/not pure ASCII/)`, `expect(log.warn).toHaveBeenCalled()`)
- What it does: checks that three situations were logged, through a `vi.fn()` logger.
- Why it cannot be Rust: `crate::logger::Logger` is a concrete struct (already ported) with no recording variant; the tests cannot observe its lines.
- What the Rust port does instead: the three tests are ported without that one assertion each; everything else they check is asserted.
