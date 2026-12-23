## The window host on Linux (and macOS)
- Original: upstream/src/main/window.ts, tray.ts, overlay/overlay-window.ts, web-viewer/viewer.ts (Electron ran them on every system)
- What it does: Electron brings one window, tray, dialog and offscreen page implementation for Windows, Linux and macOS.
- Why it cannot be Rust: it can; this is a gap, not an impossibility. crates/playout/src/win is written against Win32, WebView2 and Windows.Graphics.Capture, because what PlayOut relies on (frameless windows that resize, windows that are never activated, page swaps inside one window, offscreen pages) is not offered by the system independent window library. The counterpart for GTK and WebKitGTK is a second host, and it could be neither built nor tried on the Windows computer this port was made on.
- What the Rust port does instead: off Windows the program starts without a window host: `--stream-launch` runs, and everything that needs a window fails with the backend's own "no window" error. A Linux host has to implement `AppHost`, `ShellHost` and `WindowHost` of crates/playout-core/src/host.rs next to crates/playout/src/win.

## Frames of the offscreen overlay page
- Original: upstream/src/main/overlay/ingame/frame-pump.ts (`webPreferences.offscreen`)
- What it does: Chromium hands over each frame of a page that has no window, with the rectangle that changed.
- Why it cannot be Rust: see core_host.md; WebView2 draws into windows only.
- What the Rust port does instead: crates/playout/src/win/offscreen.rs shows the page in a window beyond every display and captures that window with Windows.Graphics.Capture, transparency included. A frame comes only when the page changed. The capture gives the whole page and no changed rectangle, so crates/playout/src/frame_diff.rs finds it by comparing the frame with the one sent before; as in the original, only that part goes into the game. Windows before 10 version 1903 cannot capture a window: `create_window` fails there and the overlay opens as a window. Before Windows 11 the captured window has Windows' yellow frame, which nobody sees, since the window is on no display.

## Levels of always-on-top windows
- Original: upstream/src/main/overlay/overlay-window.ts (`setAlwaysOnTop(true, 'screen-saver')`)
- What it does: puts a window above the others; on Windows, Electron keeps the lower levels (`floating` to `status`) below the taskbar and the higher ones above it.
- Why it cannot be Rust: Windows itself has one topmost band for programs; the difference is Electron's own bookkeeping around the taskbar.
- What the Rust port does instead: every level is the topmost band. PlayOut's overlay asks for `screen-saver` (above the taskbar), which is that; the main window is topmost for 800 ms only, to come to the front.

## Mouse buttons and typed letters a page reports
- Original: upstream/src/main/web-viewer/viewer.ts (`before-mouse-event`, `before-input-event`), upstream/src/main/window.ts (`before-input-event`)
- What it does: Chromium tells the main process of every key and mouse button before the page gets it, and the main process may keep it from the page.
- Why it cannot be Rust: WebView2 asks its host only about accelerator keys (function keys, Escape, arrows, combinations with Ctrl or Alt). It does not report letters or mouse buttons.
- What the Rust port does instead: accelerator keys go through the guards before the page gets them, as in the original. In a view (the web viewer) a small script in the page reports mouse buttons and typed letters; they reach the guards, but cannot be kept from the page.

## A page's own address when it is a `data:` address
- Original: upstream/src/main/window-park.ts (`webContents.getURL()`)
- What it does: gives the address of the page that is shown.
- Why it cannot be Rust: WebView2 gives an empty address for a `data:` page.
- What the Rust port does instead: the host remembers the address it was asked to load and reports that.
