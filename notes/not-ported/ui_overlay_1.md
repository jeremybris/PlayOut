## The local player's audio element (DOM-JS)
- Original: upstream/src/renderer/src/overlay/MusicAudio.tsx (the effects, `onEnded`)
- What it does: sets the `<audio>` element's track, calls its `play()` and `pause()`, sets its volume and mute, and starts a one-track queue over.
- Why it cannot be Rust: `src` + `load()`, `play()`, `pause()`, `volume`, `muted` and `currentTime` are members of the WebView's own media element; Dioxus has attributes and events only.
- What the Rust port does instead: five marked `// DOM-JS:` scripts in overlay/music_audio.rs (`SET_TRACK_JS`, `PLAY_JS`, `PAUSE_JS`, `SET_VOLUME_JS`, `SET_MUTED_JS`), one per effect; the queue, the volume's clamping and what a refused `play()` means stay in Rust.
