<p align="center"><img src="resources/icon.png" width="128" height="128" alt="PlayOut"></p>

# PlayOut in Rust (preview)

This branch holds PlayOut rewritten in Rust. The interface is drawn with [Dioxus](https://dioxuslabs.com/) in
Microsoft's WebView2; Electron and Node.js are not in the program. It is a port of PlayOut 0.9.137, whose source and
user guide are on the [`main` branch](https://github.com/jeremybris/PlayOut/tree/main).

**This is a preview.** The automatic tests pass and the screens were tried with sample data. It has not yet been tried
with a real library, a controller, store sign-ins, streaming between PCs, or the overlay inside a game. Only Windows
has a window; there is no usable Linux, macOS or Android app here yet.
[NOT_PORTED.txt](NOT_PORTED.txt) lists what could not be ported, what works differently and what was not verified.

## Try it

You need 64-bit Windows 10 or 11 with WebView2 (Windows normally has it). Windows 10 was not tested. Download
`PlayOut-0.9.137-rust-portable.zip` from the
[release](https://github.com/jeremybris/PlayOut/releases/tag/rust-v0.9.137), unpack the whole folder and start
`PlayOut.exe`. It is not signed, so Windows may show a warning.

It uses the same data folder as an installed PlayOut (`%APPDATA%\playout`). Close the installed one first, and give the
preview a copy of the folder:

```powershell
robocopy "$env:APPDATA\playout" "C:\PlayOut-test-data" /E
.\PlayOut.exe "--user-data-dir=C:\PlayOut-test-data"
```

To only look at the interface, with sample games: 
`.\PlayOut.exe --mock --windowed "--user-data-dir=C:\PlayOut-test-data"`.

## Build it

Install [Rust](https://rustup.rs/) and the C++ build tools of Visual Studio.

```powershell
# Start with sample data
cargo run -p playout -- --mock --windowed "--user-data-dir=C:\PlayOut-test-data"
# Write dist/win-unpacked and the portable .zip
cargo xtask dist --archive
```

`cargo test --workspace` runs the tests. Some compare with the original's files: they need Node.js and a checkout of
`main` in the folder `upstream` (`git worktree add upstream main`).

| Folder                                              | What it is                                             |
| --------------------------------------------------- | ------------------------------------------------------ |
| `crates/playout`                                    | the program: window, tray, web view                    |
| `crates/playout-core`                               | the backend: libraries, launching, metadata, streaming |
| `crates/playout-ui`                                 | the interface                                          |
| `crates/playout-shared`                             | types, settings and texts both use                     |
| `crates/playout-ingame-*`                           | the overlay inside games                               |
| `crates/playout-xbox-helper`, `playout-ps5pkg-helper` | the converters                                       |
| `crates/playout-android*`                           | the Android backend (no app yet)                       |
| `crates/playout-relay`                              | the metadata relay (Cloudflare Worker)                 |
| `crates/xtask`                                      | packaging and repository tools                         |

[PACKAGING.md](PACKAGING.md) describes the packages, [PORTING.md](PORTING.md) the rules the port followed.

## Licence

The [PlayOut License](LICENSE), as on `main`: you may use the official releases and read the code; ask before using the
code in any other way. `crates/playout-ps5pkg-helper` is under the GPL-3.0 or later. Third-party parts keep their own
licences ([docs/LICENSES.md](docs/LICENSES.md), and `LICENSES-THIRD-PARTY.txt` in the package).
