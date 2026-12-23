## The install tests' run under Electron's asar-patched fs
- Original: upstream/src/main/recomp/install-asar.test.ts (run a second time by `npm run test:electron`)
- What it does: runs the same install / update / uninstall tests inside Electron, where Node's `fs` is patched to read any *.asar file as an archive (it stats as a folder, stays open, and its folder cannot be removed).
- Why it cannot be Rust: the patched `fs` is a Chromium/Electron runtime feature; a Rust process reads the disk as it is, so there is no second file system to run the tests under.
- What the Rust port does instead: every test of the file is ported and runs once, against the plain file system (crates/playout-core/src/recomp/install_asar_tests.rs); the removal that never ends is faked through the `REMOVE_FOR_TESTS` seam in install.rs instead of a spy on `fs.rm`.
