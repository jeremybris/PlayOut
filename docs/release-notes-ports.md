PlayOut for **Linux** and **Android**: a first preview of the ports. The Windows releases are unaffected and stay
the "latest" release; these builds do not update themselves.

## Downloads

| File                              | For                                                                                      |
| --------------------------------- | ---------------------------------------------------------------------------------------- |
| `PlayOut-…-android.apk`           | Android 8 or later: phones, tablets, handhelds, Android TV. Open the file to install it. |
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

The same interface in an Android app, with the features rebuilt on Android's own APIs:

- Your installed Android games are the library (apps can be shown too); they start with one press.
- ROM folders (the ES-DE layout) are scanned and started in the Android emulators you have installed: RetroArch and
  the standalone ones.
- Cover art for ROMs without any account or key, app icons for Android games.
- Play tracking, favourites, search, the Library with its filters and tabs.
- System bar and quick panel: battery, network, volume, brightness, shortcuts into Android's settings.
- Controller, touch and remote; can be chosen as the home screen.

Details and the full list of what is and is not there: `android/README.md`.

## Notes

- First release of both ports: tested with automated builds, unit tests and smoke tests (the Linux app against
  sample Steam / Heroic / ROM libraries, the Android app on an emulator), not yet on a wide range of real devices.
- The APK is signed with PlayOut's own key, not distributed through Google Play: Android asks to allow installing
  from the browser or file manager the first time.
- On Ubuntu 24.04 or later, prefer the `.deb` (or start the AppImage with `--no-sandbox`).
