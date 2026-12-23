# Repository tooling (crates/xtask): what was not ported to Rust, and what replaces it

Batch: the repository tooling (`upstream/scripts`, `package.json` scripts, `electron-builder.yml`,
`build/installer.nsh`, `electron.vite.config.ts`, `.github/workflows`, `metadata-repo/`, `database-repo/`).
Everything that generates shipped data or checks the source is Rust now (`cargo xtask <command>`,
`crates/xtask`); the entries below are the rest. PACKAGING.md is the manual for the packaging.

Ported, for reference (not entries): build-systems.mjs, build-systems-linux.mjs, build-systems-android.mjs,
build-vr-mods.mjs (+ its tests), build-screenshot-manifest.mjs, i18n-check.mjs, make-icon.mjs, screenshot.mjs,
bench-art.mjs, build-ingame-helper.mjs, build-xbox-helper.mjs, build-ps5pkg-helper.mjs (+ ps5pkg-helper/build.mjs),
ingame-harness.mjs, packaging.test.mjs (the parts that still apply), after-pack.cjs (inside `cargo xtask dist`),
metadata-repo/scripts/{validate,build-all,check}.mjs (+ their tests from repo-template.test.ts).

## npm scripts (package.json `scripts`)
- Original: upstream/package.json
- What it does: names the commands of the Electron project (`npm run <name>`).
- Why it cannot be Rust: there is nothing to port; each script is a one-line call of an npm tool. npm, Electron, Vite, TypeScript, ESLint and Prettier are not part of a Rust workspace.
- What the Rust port does instead: replaced, script by script:
  - `format` (prettier) -> `cargo fmt`; `lint` (eslint) -> `cargo clippy --workspace`; `typecheck`, `typecheck:node`, `typecheck:web` (tsc) -> `cargo check --workspace`.
  - `dev`, `start` (electron-vite) -> `cargo run -p playout`; `build` -> `cargo build --release -p playout`.
  - `postinstall` (install-electron, electron-builder install-app-deps) -> left out (cargo fetches and builds dependencies).
  - `build:unpack` -> `cargo xtask dist`; `build:win` -> `cargo xtask dist --archive` plus the installer route of PACKAGING.md section 3; `release:win` -> the same, then the upload by hand as a draft release (no command publishes); `build:linux` -> `cargo xtask dist --archive` on Linux.
  - `build:systems-linux` -> `cargo xtask build-systems-linux`; `i18n:check` -> `cargo xtask i18n-check`; `screenshot` -> `cargo xtask screenshot`; `bench:art` -> `cargo xtask bench-art`; `make-icon` -> `cargo xtask make-icon`.
  - `scan-art-bench` (`electron . --user-data-dir=... --art-bench`) -> `cargo run --release -p playout -- --user-data-dir=<folder> --art-bench` (both switches are read by `playout_core::main_process`); no xtask command, it is one line.
  - `test`, `test:unit` (vitest) -> `cargo test --workspace`; `test:scripts` (node --test scripts/*.test.mjs) -> `cargo test -p xtask`; `cargo xtask ci` runs the generators' `--check`, i18n-check and the icon verification in one go.
  - `test:electron` -> see "scripts/test-electron.mjs" below.
  - `dev:web`, `build:web`, `dev:android`, `build:android:web`, `build:android` (the browser-only build and the Android page/APK) -> not this batch: `crates/playout-android` owns the Android build; `cargo xtask build-systems-android` is the generator step `build:android:web` ran.

## Vite, TypeScript, ESLint, Prettier and vitest configuration
- Original: upstream/electron.vite.config.ts, vite.web.config.ts, vite.android.config.ts, vitest.config.ts, eslint.config.mjs, tsconfig.json, tsconfig.node.json, tsconfig.web.json, tsconfig.android.json, .prettierrc.yaml, .prettierignore, .editorconfig, package-lock.json
- What it does: configures the bundler (three bundles: main, preload, renderer; the `@shared`/`@renderer` aliases; the build-time defines), the TypeScript projects, the linter, the formatter and the test runner.
- Why it cannot be Rust: they configure tools that only exist for a TypeScript project. Cargo has no bundling step, the aliases are crate names, and the one build-time value the page used (the app version) is `CARGO_PKG_VERSION`.
- What the Rust port does instead: left out. The workspace `Cargo.toml`, `rust-toolchain.toml` and `.cargo/config.toml` (the `xtask` alias) are their counterpart. `prettier` had one job inside a generator (scripts/build-vr-mods.mjs formatted vr-mods.json through it): that is `crates/xtask/src/prettier_json.rs`, which prints the same layout without npm and is tested against the committed file.

## scripts/test-electron.mjs
- Original: upstream/scripts/test-electron.mjs
- What it does: runs three vitest files inside Electron started as Node (`ELECTRON_RUN_AS_NODE=1`), where `fs` is Electron's asar-patched one, to test PlayOut's handling of `app.asar` archives under the same `fs` the app runs with.
- Why it cannot be Rust: the thing under test is Electron's patched `fs` module. A Rust program has one file system API (`std::fs`), which never treats an `.asar` file as a folder, so there is no second environment to run the tests in.
- What the Rust port does instead: left out. The tests it ran (`real_fs_tests.rs`, `fs_tests.rs`, `install_asar_tests.rs` in playout-core) run under plain `cargo test` like every other test.

## electron-builder configuration and its afterPack hook
- Original: upstream/electron-builder.yml, upstream/scripts/after-pack.cjs
- What it does: tells electron-builder what goes into `app.asar`, which resources ship unpacked, the Windows targets (NSIS installer, portable exe), the Linux targets (AppImage, deb, tar.gz), the names of the packages and where releases are published; the hook removes the Windows helper programs from a Linux package.
- Why it cannot be Rust: the file is the input of electron-builder, a Node tool that packs an Electron app (asar archive, Electron binaries, rcedit). There is no Electron app to pack.
- What the Rust port does instead: replaced by `cargo xtask dist` (crates/xtask/src/dist.rs, PACKAGING.md): it builds the release program, gathers it with LICENSE and `resources/` into `dist/win-unpacked` or `dist/linux-unpacked` (same folder, program and package names), leaves the Windows helpers out of a Linux package (the hook's job), writes the icon and version information into PlayOut.exe (rcedit's job, crates/xtask/src/exe_resources.rs), and with `--archive` writes the portable zip / the Linux tar.gz. `cargo xtask latest-yml` writes the updater's `latest.yml`. Not replaced by code: the self-extracting portable exe (a plain zip instead), the AppImage and the .deb (PACKAGING.md section 4 describes how to wrap the same folder; neither was built), and publishing to GitHub (done by hand, as a draft).

## The NSIS installer script
- Original: upstream/build/installer.nsh
- What it does: an NSIS include for electron-builder's installer: on uninstall and on every update it removes the install folder except Emulators, Emulation, Recompilations, VR Mods and Upgrades, all-or-nothing on an update.
- Why it cannot be Rust: it is NSIS script, run by the NSIS compiler inside the installer, and it is written against the macros and variables of electron-builder's NSIS template (`customRemoveFiles`, `${isUpdated}`, `un.atomicRMDir`, `un.restoreFiles`, `${UNINSTALL_FILENAME}`). PlayOut's updater starts the installer with that template's arguments (`--updated`, `/S`, `--force-run`), and existing installs were made by it.
- What the Rust port does instead: kept as it is, byte for byte, at crates/xtask/assets/build/installer.nsh. `cargo xtask dist --installer-project` writes the two small files electron-builder needs to wrap the gathered folder in the same installer (`electron-builder --prepackaged`, PACKAGING.md section 3). That last step was not run in this port; PACKAGING.md says what a stand-alone NSIS script would have to keep if it does not work.

## The PowerShell image scripts
- Original: upstream/scripts/build-console-icons.ps1, build-difficulty-icons.ps1, build-era-icons.ps1, build-genre-icons.ps1, prepare-console-icon-extras.ps1 (with scripts/console-icons-source.json and scripts/console-icons-extra/)
- What it does: one-off conversions of the author's own picture sets (folders on his desktop, hand-picked file by file inside the scripts) into the committed pictures of the Filters menu: scaled, cropped, masked and saved as PNG with .NET's System.Drawing (GDI+), plus console-icons.json.
- Why it cannot be Rust: it could be written in Rust; it was kept as PowerShell on purpose (the brief for this batch says so). The practical reason: their results are the committed PNG files, made with GDI+'s high-quality bicubic resampling and its PNG encoder. A Rust resampler and encoder would produce other bytes for every picture, so a port could not be checked against anything, and the source pictures are not in the repository to run it on.
- What the Rust port does instead: kept as PowerShell in crates/xtask/assets/scripts/, with their inputs beside them. Changed in the copies: `$root` is the workspace root and the output folders are the Rust tree's (`crates\playout-ui\assets\assets\{console,difficulty,era,genre}-icons`, `crates\playout-ui\assets\lib\console-icons.json`); nothing else. Run as before: `powershell -ExecutionPolicy Bypass -File crates\xtask\assets\scripts\build-console-icons.ps1 [-Source "<folder>"]`. They were not run in this port.

## GitHub Actions workflow of the app (Linux and Android)
- Original: upstream/.github/workflows/linux-android.yml
- What it does: on GitHub's runners, builds the Linux packages and the Android APK with npm, Vite, electron-builder and Gradle, smoke-tests both (xvfb, the Android emulator) and publishes them as a pre-release `ports-v<version>`.
- Why it cannot be Rust: it is configuration for GitHub's hosted service (YAML steps naming runner images, marketplace actions and repository secrets), and every step it runs is an npm or Gradle command of the Electron project.
- What the Rust port does instead: left out; no workflow file was written, because none could be run here to check it. Its Linux job maps onto `cargo xtask ci`, `cargo test --workspace`, `cargo xtask dist --archive` and the smoke test in PACKAGING.md section 6 (the Rust program reads the same `--user-data-dir=` and `--screenshot=` switches). Its Android jobs (Gradle, apksigner, the emulator smoke test, android/smoke-test.sh) belong to the Android port (`crates/playout-android`), and the release job is three `gh release` commands that stay shell.

## The metadata repository's template: workflows and Node scripts
- Original: upstream/metadata-repo/.github/workflows/build-all.yml, check.yml; upstream/metadata-repo/scripts/build-all.mjs, check.mjs, validate.mjs; README.md, schema.json, recomp-schema.json, config.json, all.json
- What it does: the content of the separate public repository PlayOut-metadata. Its two Actions run the Node scripts there: `check` validates the files of a pull request, `build-all` rebuilds all.json after a push.
- Why it cannot be Rust: the workflows are GitHub Actions YAML, and they run in that other repository, on runners that have Node preinstalled and no Rust toolchain or PlayOut source. Replacing the scripts there with a Rust program would mean shipping a compiled binary into a data repository or compiling xtask on every pull request.
- What the Rust port does instead: the template is kept whole at crates/xtask/assets/metadata-repo (that folder is what gets pushed to PlayOut-metadata; its Actions keep running the .mjs files). The scripts are also ported: `cargo xtask metadata-repo build-all [folder]` and `cargo xtask metadata-repo check [--root <folder>] <paths...>` (crates/xtask/src/metadata_repo/), reading the same schema.json and recomp-schema.json, with the tests of repo-template.test.ts that test the scripts. Both commands were compared with the Node scripts on a sample tree (same output lines, same exit codes, same all.json apart from the time). If a rule changes, change the schema (shared) and both validators.

## The PlayOut database's template
- Original: upstream/database-repo/README.md
- What it does: the README of the `database` branch of PlayOut-metadata (a text file, no code).
- Why it cannot be Rust: it is documentation.
- What the Rust port does instead: kept as it is at crates/xtask/assets/database-repo/README.md.

## Chromium as the icon's rasteriser
- Original: upstream/scripts/make-icon.mjs (`BrowserWindow` with `offscreen: true`, `capturePage`, `toPNG`)
- What it does: draws the logo SVG in an offscreen Electron window and saves the captures as the icon files.
- Why it cannot be Rust: the pixels came from Chromium's SVG renderer and its PNG encoder; neither is available without Electron.
- What the Rust port does instead: replaced by resvg (`cargo xtask make-icon`, crates/xtask/src/make_icon.rs): the same SVG, the same sizes, the same verification. The pictures are the same drawing but not the same bytes, so the committed icon files (still the Chromium renders) are only rewritten when the command is run without `--verify`. It was run with `--verify` only; a 16 px and a 64 px render are checked in the tests.

## The C++ and C# build drivers of the helper programs
- Original: upstream/scripts/build-ingame-helper.mjs (vcvars64.bat, CMake, Ninja, `anticheat_names.h`), build-xbox-helper.mjs (`dotnet publish`, NuGet's project.assets.json), build-ps5pkg-helper.mjs and upstream/ps5pkg-helper/build.mjs (git clones of PS5PKGTool and ProsperoPkgTool at pinned commits, `dotnet build`, the scan of the publish folder)
- What it does: finds MSVC or the .NET SDK, builds the helper, copies it into resources/<name> with the licence texts of what is inside it and a version file.
- Why it cannot be Rust: the toolchain-driving half has nothing left to drive: the helpers are Rust crates of this workspace now (playout-ingame-*, playout-xbox-helper, playout-ps5pkg-helper), so there is no vcvars environment, no CMake project, no NuGet restore and no upstream C# source to fetch and patch.
- What the Rust port does instead: replaced by `cargo xtask build-ingame-helper`, `build-xbox-helper` and `build-ps5pkg-helper` (crates/xtask/src/build_helpers.rs): `cargo build --release` of the crate, the same copy into resources/<name>, the same version files. LICENSES.txt is rebuilt for what a Rust build contains: the texts of the upstream projects each helper was ported from (crates/xtask/assets/{xbox,ps5pkg}-helper/UPSTREAM-LICENSES.txt, cut from the files the original builds wrote) followed by the licence files of every crate `cargo metadata` says is linked in, and the standard library's. `anticheat_names.h` is `crates/playout-ingame-common/src/anticheat_names.rs`, rewritten from crates/xtask/assets/ingame-helper/common/anticheat_names.json only when its lists differ (a test checks they agree today). The checks that nothing of ProsperoPkgTool's package-building keys ships, and the PS5 helper's source archive (GPL), are kept. VendoredFlac.dll and the .NET runtime notices are gone with the C# build. None of the three commands was run here, because each replaces the committed C# / C++ builds in resources/; only their licence collection was run against the real workspace (it finds a text for every linked crate).
