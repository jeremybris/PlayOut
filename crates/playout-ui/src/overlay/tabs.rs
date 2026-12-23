//! The overlay's Performance, Downloads and Music tabs: the port of overlay/tabs.tsx.

use dioxus::prelude::*;

use super::game_actions::GameActions;
use super::ingame::is_ingame_overlay;
use super::local_music::LocalMusic;
use super::now_playing::NowPlaying;
use super::overlay_store::OverlayTab;
use super::parts::OverlayGroup;
use super::profile_section::ProfileSection;
use super::quick_tiles::QuickTiles;
use super::shared::rail_key;
use crate::components::download_queue_list::DownloadQueueList;
use crate::i18n::use_t;

/// Performance tab: the game actions, the power profiles and the quick tiles.
#[component]
pub fn PerformanceTab(active: bool) -> Element {
    rsx! {
        GameActions { focus_key: "overlay:game" }
        ProfileSection {}
        QuickTiles { active }
    }
}

/// Downloads tab: PlayOut's install queue (one game downloads at a time, whatever the store), the active download's
/// progress first. Focus falls back to the rail entry when the list empties under it.
#[component]
pub fn DownloadsTab() -> Element {
    let t = use_t();
    rsx! {
        OverlayGroup { title: t.t("overlay.downloads.title"),
            DownloadQueueList {
                focus_key: "overlay:downloads",
                fallback_focus_key: rail_key(OverlayTab::Downloads),
            }
        }
    }
}

/// Music tab: what Windows is playing, then the local player. `active`: polled only while shown and open. The in-game
/// overlay has no local player (the window overlay's page plays the music folder and keeps playing): Windows' media
/// controls only.
#[component]
pub fn MusicTab(active: bool) -> Element {
    let t = use_t();
    rsx! {
        NowPlaying { active }
        if is_ingame_overlay() {
            p { class: "ov-hint", {t.t("overlay.music.ingameHint")} }
        } else {
            LocalMusic {}
        }
    }
}
