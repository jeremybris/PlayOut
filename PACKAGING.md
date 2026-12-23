# Packaging PlayOut (Rust)

The Electron build was packaged by electron-builder (`electron-builder.yml`, `scripts/after-pack.cjs`,
`build/installer.nsh`). The Rust build is packaged by `cargo xtask dist` and, for the Windows installer, by the
NSIS route described below. All tooling is the crate `crates/xtask`; `cargo xtask help` lists every command.

`cargo xtask` is an alias (`.cargo/config.toml`) for `cargo run --quiet --package xtask --`. xtask depends on no
other crate of the workspace, so it builds and runs even while the app's crates do not.

## 1. What a package is

PlayOut finds its data files beside its program: `<folder of the program>/resources`
(`crates/playout-core/src/host/os.rs`, `default_app_path`; a development build walks up to the workspace's
`resources/`). The translations and the page's pictures are compiled into the program. So a package is one folder:

```text
dist/win-unpacked/                 dist/linux-unpacked/
  PlayOut.exe                        playout
  LICENSE                            LICENSE
  LICENSES-THIRD-PARTY.txt           LICENSES-THIRD-PARTY.txt
  resources/                         resources/
    icon.png                           icon.png
    systems/  vr/                      systems/  vr/
    ingame/  xbox/  ps5pkg/            (no ingame, xbox, ps5pkg: they are Windows programs)
```

The folder names, the program names and the file names of the packages are those electron-builder used, so
nothing that refers to them (the updater, the release page, the install folder of an existing user) changes.

A release build is a packaged build: `is_packaged()` is `!cfg!(debug_assertions)`.

## 2. `cargo xtask dist`

```text
cargo xtask dist [--target <triple>] [--out <folder>] [--no-build] [--no-stamp] [--archive] [--installer-project]
```

1. Runs `cargo build --release -p playout` (with `--target <triple>` when given). `--no-build` skips it and takes
   the program already in `target/[<triple>/]release` (`CARGO_TARGET_DIR` is honoured). The build replaces the
   builder's home and workspace folders in the paths the program holds, so that it does not carry a user name.
2. Empties `dist/win-unpacked` (or `dist/linux-unpacked`; `--out` replaces `dist`) and copies into it the program
   under its packaged name, `LICENSE` and `resources/`. A Linux package leaves out `resources/xbox`,
   `resources/ps5pkg` and `resources/ingame`. It also writes `LICENSES-THIRD-PARTY.txt`: `docs/LICENSES.md` and
   the licence of every crate linked into the program.
3. Windows: writes the icon (`crates/xtask/assets/build/icon.ico`) and the version information (product name,
   version, copyright) into `PlayOut.exe`, as electron-builder did. This uses the Windows resource-update
   functions, so a Windows package must be made on Windows; `--no-stamp` leaves the program as built.
4. Checks the folder: the program, the licence, the emulator definitions, the VR catalogue and, on Windows, the
   three helpers must be there. A missing file is printed and the command exits with 1.
5. `--archive` writes the portable package beside the folder: `PlayOut-<version>-portable.zip` on Windows,
   `PlayOut-<version>-linux-<arch>.tar.gz` on Linux, each with one top folder `PlayOut-<version>`.
6. `--installer-project` (Windows) writes `package.json` and `electron-builder.yml` into the output folder for
   the installer route of section 3.

The version is the workspace's (`[workspace.package] version` in `Cargo.toml`).

What changed against the Electron packages:

- The portable package is a plain archive, not electron-builder's self-extracting `-portable.exe`: there is
  nothing to extract at each start, the user unpacks it once. The .zip holds `resources/portable.txt`, which
  tells PlayOut that it is portable: an update then opens the release page and never starts the installer.
- There is no `app.asar` and no `node_modules`: the checks of `scripts/packaging.test.mjs` on what ends up in
  them are gone with them (`crates/xtask/src/packaging_tests.rs` keeps the checks that still apply).
- Windows needs the WebView2 runtime, which Windows 10 and 11 carry; Electron brought its own Chromium.

## 3. The Windows installer

PlayOut's updater (`crates/playout-core/src/host/updater.rs`) downloads the installer named in the newest
release's `latest.yml`, checks its SHA-512 and starts it with `--updated`, `/S` (silent) and `--force-run`. Those
are the arguments of electron-builder's NSIS installer, and `build/installer.nsh` (kept, byte for byte, as
`crates/xtask/assets/build/installer.nsh`) is written against that installer's macros (`customRemoveFiles`,
`${isUpdated}`, `un.atomicRMDir`, `un.restoreFiles`): on uninstall and on every update it removes the install
folder except `Emulators`, `Emulation`, `Recompilations`, `VR Mods` and `Upgrades`.

So the installer stays electron-builder's NSIS installer, wrapped around the folder `cargo xtask dist` gathered.
electron-builder packs an already built folder with `--prepackaged`:

```text
cargo xtask dist --installer-project
npx electron-builder --projectDir dist --prepackaged dist/win-unpacked --win nsis --publish never
cargo xtask latest-yml dist/PlayOut-<version>-setup.exe      (only if electron-builder wrote no latest.yml)
```

`--installer-project` writes `dist/package.json` (name, version) and `dist/electron-builder.yml`: the `appId`,
`productName`, `nsis` and `publish` settings of the Electron build's configuration, with `nsis.include` pointing
at the kept `installer.nsh`. The result is `dist/PlayOut-<version>-setup.exe`. This needs Node and downloads
electron-builder and its NSIS; nothing of Electron itself goes into the package.

`cargo xtask latest-yml <installer>` writes `latest.yml` beside an installer in the exact shape the updater
reads (`version`, `files[url, sha512, size]`, `path`, `sha512`, `releaseDate`).

**Not verified here:** `cargo xtask dist` and `cargo xtask latest-yml` were run in this port (against a stand-in
program, since `crates/playout` did not build yet); the `electron-builder --prepackaged` step was not run. If
electron-builder refuses a folder without an Electron program, the fallback is a stand-alone NSIS script, which
must then re-implement what the updater and the existing installs rely on: the `--updated`, `/S` and
`--force-run` arguments, the same install folder and uninstall registry key (`appId` `com.playout.app`), and
`installer.nsh`'s keep-list. Until one of the two has been run end to end on a release build, publish the
portable zip only: a `latest.yml` that names an untested installer breaks every user's update.

Releases stay drafts until every file is uploaded (`latest.yml` last), as before: the updater reads the latest
public release.

## 4. Linux

`cargo xtask dist --archive` on Linux (or `--target x86_64-unknown-linux-gnu` with a cross toolchain) gives
`dist/linux-unpacked` and `PlayOut-<version>-linux-x64.tar.gz`. The program is marked executable inside the
archive wherever the archive is written.

electron-builder also made an AppImage and a `.deb`. xtask does not build them; both wrap the same folder:

- `.deb`: install `dist/linux-unpacked` as `/opt/PlayOut`, link `/usr/bin/playout` to `/opt/PlayOut/playout`, add
  a `playout.desktop` (Name `PlayOut`, Category `Game`, Icon `playout`) and
  `crates/xtask/assets/build/icon.png` as `/usr/share/icons/hicolor/1024x1024/apps/playout.png`. `cargo deb` does
  this from `[package.metadata.deb]` in `crates/playout/Cargo.toml`. The dependency list of the Electron build
  (libnss3, libxss1, ...) no longer applies: read the real one from `ldd dist/linux-unpacked/playout` on the
  build machine (a wry/WebKitGTK program needs the WebKitGTK and GTK 3 runtime packages).
- AppImage: the same folder as an AppDir (`AppRun` starting `playout`, the `.desktop` file and the icon at its
  top), packed with `appimagetool`. WebKitGTK must come from the system or be bundled with `linuxdeploy`'s GTK
  plugin.

Neither was built in this port (the work was done on Windows).

## 5. The helper programs

The three helpers in `resources/` are committed build results, rebuilt by hand after a change, as before:

```text
cargo xtask build-ingame-helper     resources/ingame   (crates/playout-ingame-helper, -hook; also builds the test game)
cargo xtask build-xbox-helper       resources/xbox     (crates/playout-xbox-helper)
cargo xtask build-ps5pkg-helper     resources/ps5pkg   (crates/playout-ps5pkg-helper; also writes its source archive)
cargo xtask ingame-harness          end-to-end check of the overlay against the test game
```

Each is a `cargo build --release` of its crate (Windows only), then the copy into `resources/<name>` with
`LICENSES.txt` (the licence texts of the upstream projects the helper was ported from and of every Rust crate
linked into it, read from `cargo metadata`) and a version file. No MSVC/CMake/Ninja project and no .NET SDK is
needed any more. Running one of them **replaces** the committed C# / C++ builds in `resources/<name>`; none was
run in this port, so `resources/` still holds the original builds.

## 6. Checks before a release (what CI runs)

```text
cargo xtask ci                      every generator with --check, i18n-check, the icon files
cargo test --workspace              all unit tests (cargo test -p xtask: the tooling's own)
cargo xtask dist --archive          the package; exits 1 when a file is missing
```

Smoke test of a package, as the workflow did for the Linux one:

```text
dist/linux-unpacked/playout --user-data-dir="$PWD/smoke/data" --screenshot="$PWD/smoke/home.png"
test -s smoke/home.png
```

The GitHub workflow of the Electron build (`.github/workflows/linux-android.yml`) is not carried over; its jobs
map onto the commands above, and the Android half belongs to `crates/playout-android` (see
`notes/not-ported/tooling.md`).

## 7. Regenerating shipped data

```text
cargo xtask build-systems [--check]           resources/systems/{systems,find-rules,mame-assets}.json
cargo xtask build-systems-linux [--check]     resources/systems/linux/*.json
cargo xtask build-systems-android [--check]   resources/systems/android/*.json
cargo xtask build-vr-mods [--check]           resources/vr/vr-mods.json (network)
cargo xtask make-icon                         the icon files, from the logo in crates/xtask/src/make_icon.rs
```

Their inputs that are not shipped (the ES-DE extracts, the hand-added VR mods) are in `crates/xtask/assets/`
under their original paths.
