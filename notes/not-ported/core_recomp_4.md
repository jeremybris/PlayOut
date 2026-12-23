Nothing left out: every test of cloud.test.ts, consoles.test.ts and executables.test.ts has its counterpart (the ones that
spied on `fs.readdir` / `fs.lstat` go through the test seams of `recomp/saves.rs`).
