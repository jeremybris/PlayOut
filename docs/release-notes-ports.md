PlayOut for **Linux** and **Android**: a first preview of the ports. The Windows releases are unaffected and stay
the "latest" release; these builds do not update themselves.

## Downloads

| File                              | For                                                                                      |
| --------------------------------- | ---------------------------------------------------------------------------------------- |
| `PlayOut-…-android.apk`           | Android 7 or later: phones, tablets, handhelds, Android TV. Open the file to install it. |
| `PlayOut-…-linux-x86_64.AppImage` | Any Linux distribution: `chmod +x` and run.                                              |
| `PlayOut-…-linux-amd64.deb`       | Debian, Ubuntu, Mint, Pop!\_OS: `sudo apt install ./PlayOut-…-linux-amd64.deb`           |
| `PlayOut-…-linux-x64.tar.gz`      | Anything else: unpack and run `./playout`.                                               |

## Linux

The same application as on Windows, with the Windows parts replaced:

- Steam is read natively (native package, Flatpak or Snap; every library folder; Proton games included).
- Epic Games and GOG are read from Heroic Games Launcher and started through it.
- ROM folders use the same layout and systems; emulators are found with ES-DE's Linux rules (PATH, Flatpak,
  AppImages), RetroArch cores in `~/.config/retroarch/cores`.
- Native games: add any program or scan a folder.
- Play tracking, artwork and metadata, RetroAchievements, the system bar (battery, network, Bluetooth, volume,
  brightness), power mode, sleep / restart / shut down, start with the system.

Not in the Linux build: EA App, Battle.net, Ubisoft Connect and Xbox (no Linux clients), one-click emulator setup,
Nucleus Co-op, the Upgrade menu (DLSS, OptiScaler, compression), recompilations, VR mods, streaming between PCs,
ROM conversion, the in-game overlay and the Windows power tools. Details: `docs/LINUX.md`.

## Android

PlayOut's own interface and backend code in an Android app (`android/`), with Android in place
of Windows:

- Installed Android games are found by a scan, with a cover drawn from each app's icon; other apps you installed are
  added hidden (Show hidden games, then Unhide). They start with one press.
- ROM folders (the ES-DE layout) use the same scanner as on Windows and start in the Android emulators you have
  installed: 105 emulators across 180 systems, from ES-DE's Android definitions.
- Cover art for ROMs without any account or key (libretro thumbnails); signed in under Settings › Metadata, the same
  scrapers as on Windows; HowLongToBeat times, the PlayOut database, ES-DE gamelist import.
- Play tracking, favourites, search, the Library with its filters and tabs, the edit sheet, every language.
- System bar and quick panel: battery, network, volume, brightness, shortcuts into Android's settings.
- Controller, touch and remote; can be chosen as the home screen.

Windows-only features (the PC stores, Co-Op, upgrades, recompilations, VR mods, streaming, the overlay,
RetroAchievements sign-in) are left out. Details: `android/README.md`.

## Notes

- First release of both ports: tested with automated builds, unit tests and smoke tests (the Linux app against
  sample Steam / Heroic / ROM libraries, the Android app on an emulator), not yet on a wide range of real devices.
- The APK is signed with PlayOut's own key, not distributed through Google Play: Android asks to allow installing
  from the browser or file manager the first time.
- On Ubuntu 24.04 or later, prefer the `.deb` (or start the AppImage with `--no-sandbox`).
