# PlayOutPs5Pkg (Rust port)

PlayOut's PS5 package helper: a small console program that unpacks **fake/debug PS5 packages (FPKG)** into game
folders, so the folder holds exactly what [PS5PKGTool](https://github.com/pearlxcore/PS5PKGTool)'s Extract writes: the
game's files plus the package's `sce_sys` metadata (`param.json`, artwork, trophies…).

This crate is the Rust port of `upstream/ps5pkg-helper` (C#). The C# helper is a thin command line over two C#
libraries it links; here the parts of both that the helper runs are ported too, so the program has no .NET in it:

| Rust | Ported from |
| --- | --- |
| `src/main.rs`, `src/json_line.rs` | `upstream/ps5pkg-helper/Program.cs` (and System.Text.Json's line format) |
| `src/sony_pkg_reader.rs`, `src/sony_pkg_models.rs`, `src/sony_engine_package_access.rs`, `src/game_file_system.rs`, `src/sony_package_extraction.rs` | PS5PKGTool.Core (GPL-3.0), commit `40832abcc6f4444e4e4c54f5080a92b2547e87ac` |
| `src/prospero/` | ProsperoPkgTool (MIT), the package engine, commit `035c0e285e01d5596ec57991235c868423ff476d` |
| `src/dotnet.rs` | the .NET behaviour the ported code relies on (exception kinds and messages, checked arithmetic, paths, streams) |

PlayOut runs it for Settings › Convert › PlayStation 5 › PKG → Game Folder. It is a separate program under the GPL-3.0,
like PS5PKGTool; PlayOut only starts it as a child process.

- **Fake/debug packages only.** Retail packages are locked with Sony's keys and are refused before anything is
  written. Update (patch) packages are refused too (they need their base package). The passcode is PS5PKGTool's
  default (32 zeros) unless `--passcode` gives another.
- Nothing proprietary is in it: only the readers and decoders of the engine are ported. Its package-building side
  (the embedded `Keys\*.bin` and `Resources\right.sprx`) is not, and neither is anything of Oodle, `libScePubTools`
  or LibProsperoPkg. The Kraken decoder is the engine's own managed one, ported.

## Commands

```
PlayOutPs5Pkg info    <package.pkg>
PlayOutPs5Pkg extract <package.pkg> <outDir> [--passcode <32 characters>]
PlayOutPs5Pkg --version | --help
```

Each stdout line is one JSON object (everything else goes to stderr), byte for byte what the C# helper prints:

- `info`: `{"type":"done","kind":"fpkg|retail|patch|metadata|unknown","unpackable":true|false,"contentId":"…","contentType":…,"size":…}`.
- `extract`: `{"type":"progress","phase":"reading",…}` while the package image is decrypted and decompressed
  (this step reports nothing and cannot be cancelled: stop the process), then
  `{"type":"progress","done":<bytes>,"total":<bytes>,"percent":<0-100>,"path":"…"}` at most 4 times a second, then
  `{"type":"done","dest":"…","files":<n>,"bytes":<n>,"seconds":<s>}`.
  `outDir` must not exist: the files go to a staging folder beside it (`<outDir>.extracting.<id>`) that is moved into
  place only when every file is written, and deleted on a failure.
- Errors: `{"type":"error","code":"retail|patch|notPs5|unsupported|exists|passcode|missing|failed","message":"…"}`,
  exit code 1 (2 for wrong arguments, with the usage on stderr).
- `--version`: `{"type":"version","version":"1.0.0","engine":"1.0.0.0"}` (`engine` is the version of the
  PS5PKGTool.Core this is a port of).

Memory: packages whose unpacked image is under 2 GiB are decoded in memory (about their compressed plus unpacked
size); larger ones are read from the package file as the files are written.

## Build

`cargo build -p playout-ps5pkg-helper --release` makes `target/release/PlayOutPs5Pkg.exe`. PlayOut looks for it as
`resources\ps5pkg\PlayOutPs5Pkg.exe`; `LICENSE` and `LICENSES-THIRD-PARTY.txt` of this folder go beside it.

## Tests

`cargo test -p playout-ps5pkg-helper`. The tests that need a real package read its path from
`PLAYOUT_PS5PKG_FIXTURE` (PS5PKGTool's test package `lpp120-mixed.pkg`, a small fake package made with the default
passcode) and do nothing when it is not set: the package is not kept in this repository. With it they check the
output lines, the SHA-256 of every unpacked file and that the in-memory and the file-backed readers give the same
image.

## Licence

GPL-3.0-or-later (`LICENSE`). PS5PKGTool © pearlxcore, GPL-3.0; ProsperoPkgTool © pearlxcore, MIT.
`LICENSES-THIRD-PARTY.txt` holds the licence and notice texts of what is compiled into the exe (also the Rust crates
and the Rust standard library).
