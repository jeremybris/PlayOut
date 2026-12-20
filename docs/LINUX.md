# PlayOut on Linux

PlayOut started as a Windows launcher. The Linux build is the same application (the same Electron shell, the same
interface, the same `library.json`), with the parts that talk to Windows replaced by their Linux counterparts and the
tools that only exist for Windows left out. What a build offers on each system is one table,
[`src/shared/host-platform.ts`](../src/shared/host-platform.ts); the interface hides what the table says the system
does not have.

## Install

Three packages are built (`npm run build:linux`, or the `Linux and Android` workflow):

| File                                      | For                                                                                    |
| ----------------------------------------- | -------------------------------------------------------------------------------------- |
| `PlayOut-<version>-linux-x86_64.AppImage` | Any distribution. `chmod +x` it and run it; no installation.                           |
| `PlayOut-<version>-linux-amd64.deb`       | Debian, Ubuntu, Mint, Pop!\_OS: `sudo apt install ./PlayOut-<version>-linux-amd64.deb` |
| `PlayOut-<version>-linux-x64.tar.gz`      | Anything else: unpack and run `./playout`.                                             |

Ubuntu 24.04 and later restrict the user namespaces Chromium's sandbox needs for programs that are not installed
system-wide. If the AppImage stops at start with a sandbox error, install the `.deb` (its sandbox helper is set up by
the package), or start the AppImage with `--no-sandbox`.

PlayOut keeps its data in `~/.config/PlayOut` (library, settings, sessions, image cache, logs).

## What works

| Feature                            | On Linux                                                                                                                                                                                                                    |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Steam                              | Read natively: `~/.steam/steam`, `~/.local/share/Steam`, the Flatpak and the Snap, every library folder, play time, Steam's own cached artwork. Games start through `steam steam://rungameid/<id>` (Proton included).       |
| Epic Games, GOG                    | Read from [Heroic Games Launcher](https://heroicgameslauncher.com) (native or Flatpak), the Linux client for both stores. Games start through `heroic://launch`, so Heroic applies the Wine prefix and the game's settings. |
| ROM folders                        | The same ES-DE folder layout and the same 195 systems.                                                                                                                                                                      |
| Emulators                          | Found with ES-DE's Linux find rules: programs on `PATH`, Flatpak exports, AppImages in `~/Applications`, `~/.local/bin`, `~/bin`. RetroArch cores are `.so` files in `~/.config/retroarch/cores` (or the Flatpak's folder). |
| PC games                           | Add any program (native binary, `.sh`, `.AppImage`, Unity's `.x86_64`), or scan a folder: executable files are the candidates.                                                                                              |
| Play tracking                      | Sessions, play time, last played. Running games are found in `/proc`; a Wine / Proton process counts for the game whose folder its `.exe` is in.                                                                            |
| Artwork and metadata               | Unchanged: SteamGridDB, IGDB, ScreenScraper, TheGamesDB, Steam, GOG, HowLongToBeat, LaunchBox player counts, RetroAchievements.                                                                                             |
| Quick panel (Power button)         | Battery (`/sys/class/power_supply`), network (NetworkManager's `nmcli`, else sysfs), Bluetooth (rfkill), volume (`wpctl`, else `pactl`, else `amixer`), brightness (logind, else `brightnessctl`), CPU / memory / GPU load. |
| Power                              | Power mode through power-profiles-daemon (`powerprofilesctl`); sleep, restart and shut down through `systemctl`.                                                                                                            |
| Start with the system              | An XDG autostart entry, `~/.config/autostart/playout.desktop`.                                                                                                                                                              |
| Controller, keyboard, mouse, touch | Unchanged (Chromium's Gamepad API reads SDL-mapped controllers on Linux).                                                                                                                                                   |

## PeerParty: LAN play and split-screen

The game page's PeerParty (LAN play) and Split-screen squares work on Linux too, for the same games as on Windows
(installed Windows games run through Proton, with no anti-cheat). PlayOut downloads PeerParty's Linux / SteamOS build,
`PeerParty-Linux-SteamOS.AppImage` (2.0 and later), into `~/.config/PlayOut/PeerParty`, checks it against the
release's `.sha256` file and GitHub's digest, makes it executable and runs it directly: it finds the game's Proton
(Steam, Heroic, Lutris) or Wine itself. Split-screen starts one player per controller (Steam Input's virtual pads are
counted once). In SteamOS Game Mode Gamescope shows one display, so every pane shares it. Close game does not signal
PeerParty (it takes SIGTERM as a crash and would leave its copies running): each copy gets SIGTERM, and what is still
running 12 s later gets SIGKILL. PlayOut takes the highest-version release that has the AppImage, so a Windows-only
1.x patch never replaces the 2.0 line.

## Offline Mode

Settings › Library › Offline Mode works on Linux too, for installed Windows games (run through Proton) without
anti-cheat; native Linux games and games whose program PlayOut can't find start normally, with a notice. PlayOut
downloads code-reviewer-x/PeerParty's nightly `peerparty-linux-x86_64.tar.gz` into `~/.config/PlayOut/PeerPartyOffline`,
checks it against its `.sha256` file and GitHub's digest (each when the release gives it, at least one required), and
unpacks only its `peerparty` (the Linux launcher) and,
beside it, `peerparty.exe` (the Windows build it runs inside Proton), both made executable. That launcher finds the
game's Proton or Wine itself. It is kept apart from the AppImage LAN play and split-screen use.

## What is left out

These exist only as Windows programs or Windows APIs, and are hidden in the Linux build:

- EA App, Battle.net, Ubisoft Connect and the Xbox app (no Linux client; their games are reachable through Steam or
  Heroic when they are sold there).
- One-click emulator setup (the bundled presets download Windows builds). Install emulators with the distribution's
  package manager or Flatpak; PlayOut finds them.
- DLSS swapping / OptiScaler / game compression (the Upgrade menu),
  recompilations, VR mods, the Steam DLC manager, PC save backup, ROM conversion and Trim Games.
- Streaming between PCs (it drives Sunshine and Moonlight builds for Windows) and the syncs that ride on it.
- The in-game Home overlay, the Home button remaps, RTSS, Auto HDR, Dynamic TDP, "Free up memory", Enhanced
  Sleep/Wake and controller wake.
- Shortcuts into the system's settings pages (every desktop environment has its own).
- Self-update: Settings › About links to the releases page instead.

Store account sign-in (owned games shown greyed out, achievements) uses the stores' web APIs and is offered, but
installing a game from PlayOut hands over to the store client, which on Linux is Steam only.

## How the port is organised

| Area                 | Windows                                       | Linux                                                                                                |
| -------------------- | --------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| System status        | `system/status.ts` (PowerShell worker)        | `system/linux.ts`                                                                                    |
| PowerShell, registry | `system/powershell.ts`, `ps-worker.ts`        | answer "unavailable" at once; nothing is spawned                                                     |
| Known folders        | `%APPDATA%`, `%LOCALAPPDATA%`, …              | XDG folders (`util/paths.ts`)                                                                        |
| Steam                | registry + `steam.exe`                        | `detectSteamLinux` in `providers/steam.ts`                                                           |
| Epic, GOG            | `providers/epic.ts`, `gog.ts`                 | `providers/heroic.ts`                                                                                |
| Process list         | CIM through PowerShell, `tasklist`            | `launcher/linux-processes.ts` (`/proc`)                                                              |
| Stopping a game      | `taskkill /T`                                 | SIGTERM then SIGKILL to the process group                                                            |
| Emulator rules       | `resources/systems/{systems,find-rules}.json` | `resources/systems/linux/…`, generated by `scripts/build-systems-linux.mjs` from ES-DE's Linux files |
| Launch at login      | `app.setLoginItemSettings`                    | `system/linux-autostart.ts`                                                                          |
| Packaging            | NSIS installer, portable exe                  | AppImage, deb, tar.gz (`electron-builder.yml`, `linux:`)                                             |

The Windows-only services are still constructed on Linux (the IPC handlers hold them) but never started
(`src/main/index.ts`, `caps.*`).

## Development

```sh
npm ci
npm run dev            # the app, with hot reload
npm run build:linux    # typecheck, build, package into dist/
npx vitest run         # unit tests (the Linux modules have their own: *linux*.test.ts, heroic.test.ts)
node scripts/build-systems-linux.mjs   # regenerate the Linux emulator definitions
```
