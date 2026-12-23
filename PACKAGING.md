# Packaging PlayOut (Rust)

The Electron build was packaged by electron-builder (`electron-builder.yml`, `scripts/after-pack.cjs`,
`build/installer.nsh`). The Rust build is packaged by `cargo xtask dist` and, for the Windows installer, by
`cargo xtask installer`. All tooling is the crate `crates/xtask`; `cargo xtask help` lists every command.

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
   builder's home and workspace folders in the paths the program holds, so that it does not carry a user name. On
   Windows it links the Visual C++ runtime into the program: Windows does not come with it.
2. Empties `dist/win-unpacked` (or `dist/linux-unpacked`; `--out` replaces `dist`) and copies into it the program
   under its packaged name, `LICENSE` and `resources/`. A Linux package leaves out `resources/xbox`,
   `resources/ps5pkg` and `resources/ingame`. It also writes `LICENSES-THIRD-PARTY.txt`: `docs/LICENSES.md` and
   the licence of every crate linked into the program.
3. Windows: writes the icon (`crates/xtask/assets/build/icon.ico`) and the version information (product name,
   version, copyright) into `PlayOut.exe`, as electron-builder did. This uses the Windows resource-update
   functions, so a Windows package must be made on Windows; `--no-stamp` leaves the program as built.
4. Checks the folder: the program, the licence, the emulator definitions, the VR catalogue and, on Windows, the
   three helpers must be there, and `PlayOut.exe` must not need the Visual C++ runtime. What is wrong is printed and
   the command exits with 1.
5. `--archive` writes the portable package beside the folder: `PlayOut-<version>-portable.zip` on Windows,
   `PlayOut-<version>-linux-<arch>.tar.gz` on Linux, each with one top folder `PlayOut-<version>`.
6. `--installer-project` (Windows) writes `package.json` and `electron-builder.yml` into the output folder for
   section 3. `cargo xtask installer` passes it by itself.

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
are the arguments of electron-builder's NSIS installer, and `build/installer.nsh` (kept, with small changes, as
`crates/xtask/assets/build/installer.nsh`) is written against that installer's macros (`customRemoveFiles`,
`${isUpdated}`, `un.atomicRMDir`, `un.restoreFiles`): on every update it removes the install folder except
`Emulators`, `Emulation`, `Recompilations`, `VR Mods`, `Upgrades` and `roms`.

So the installer stays electron-builder's NSIS installer, wrapped around the folder `cargo xtask dist` gathers:

```text
cargo xtask installer [--out <folder>] [--archive]
```

1. Installs electron-builder into `target/installer-tool` with `npm ci`, in the version its lock file pins
   (`crates/xtask/assets/installer-tool`); later runs use what is there. This needs Node.js 22.12 or later. The first
   run downloads NSIS and 7-Zip too. Nothing of Electron goes into the package.
2. Removes this version's packages of an earlier run, then runs `cargo xtask dist --installer-project`, with
   `--archive` for the portable .zip as well. The program is always built.
3. Lets electron-builder wrap `dist/win-unpacked` (`--prepackaged`) into `dist/PlayOut-<version>-setup.exe`.
4. Writes `dist/latest.yml`, as `cargo xtask latest-yml <installer>` does, in the exact shape the updater reads
   (`version`, `files[url, sha512, size]`, `path`, `sha512`, `releaseDate`).

The settings (`dist/electron-builder.yml`) are the Electron build's: the same `appId`, so the same uninstall entry and
folder. **It therefore replaces an installed PlayOut, the Electron version too**, and uses the same data. Running the
Electron version's installer again goes back. Different are `packElevateHelper: false` (the Rust updater does not use
`elevate.exe`), `electronVersion` (electron-builder does not start without one) and `nsis.include`: it names
`crates/xtask/assets/build/installer-rust.nsh`, which includes the kept `installer.nsh` and adds:

- its own check for a running PlayOut. electron-builder's counts processes in a way that fails when there is exactly
  one, and the Rust version is one process. On an update it waits up to 70 seconds for PlayOut to save and close; run
  by hand it asks first (it closes PlayOut without asking when installing for all users or into another folder).
  Emulators and games running from the folders it keeps are left alone;
- the removal of `resources/portable.txt`, for an installation over an unpacked portable copy;
- a question whether to open Microsoft's download page when WebView2 is missing.

### Uninstalling

A real uninstall (never an update) deletes everything of PlayOut's on the PC. The uninstaller asks, with a checkbox that
starts unticked, whether the user's own data goes too, and then runs
`PlayOut.exe --uninstall-cleanup [--delete-personal-data]` (`crates/playout-core/src/uninstall`), which only does
something when the uninstaller started it. It puts back what PlayOut changed (disc images set aside, Steam's Guide
button, Game Bar, Auto HDR, power settings, sleep and wake settings, the power helper, firewall rules; one administrator
prompt, and only when there is something to do), then deletes PlayOut's folders and registry values.

- **Never deleted: the Emulation folder in use, any folder named `Emulation`, any folder named `roms` that holds
  something.** Links into them are removed as links. This is why PlayOut does the deleting and not the NSIS script:
  `RMDir /r` follows junctions.
- Unticked, the user's data in `%APPDATA%\playout` stays (library, tabs, favourites, settings, sign-ins, play time,
  artwork, save backups). A silent uninstall (`/S`) never deletes it.
- Left alone: programs with an uninstaller of their own (PawnIO, RivaTuner, ViGEmBus, the Visual C++ runtimes) and files
  put into games' folders. After an uninstall for all users that another account approved, that account's data is the one
  looked at.

### Versions up to 0.9.137

They need a fresh installation. They show nothing of a release but its version, so `latest.yml` carries
`+Fresh-installation-required` behind it (`FRESH_INSTALL_NOTE` in `crates/xtask/src/dist.rs`; it does not count when
versions are compared, and later versions do not show it). The installer such a version starts then asks: OK removes the
old version and installs the new one with the user's data kept, Cancel goes back to the old one. Do not upload a
`.blockmap`, and put the same notice at the top of the release's text.

The installer is not signed, so Windows may show a warning.

**What was tested.** The real installer in Wine: a first installation, uninstalling and reinstalling, over Electron
0.9.137 (by hand and as an update), over itself, back to Electron, over a portable copy, with the registered folder
gone or moved, and into a folder with spaces and an accent. On Windows 11, a copy of it under another name with a small
program inside: installation, an update while it runs, uninstalling while it runs, a folder with an apostrophe, and a
file another program holds open (the old version is put back whole and a message says so). Not tested: an installation
for all users, Windows 10, and an update downloaded from a real release.

As long as releases of the Electron version are published as the latest one, an installed Rust version offers the next
of them as its update, which puts the Electron version back.

Say explicitly whether a release is the latest one (`gh release create --latest=false`): GitHub decides by itself
otherwise, and every installed PlayOut reads `latest.yml` from that release. As the latest one, a release of the Rust
version replaces older installed Electron versions through their update; without a `latest.yml` in it, every update
check fails.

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
cargo xtask installer --archive     the package, the installer and the portable .zip (Windows; elsewhere: dist --archive)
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
