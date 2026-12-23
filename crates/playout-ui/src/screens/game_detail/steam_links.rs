//! The Steam links grid right of the feature grid (steam_links_grid.rs): which squares a game has, their focus keys and
//! order. The port of steamLinks.ts.

use playout_shared::web_viewer::{
    steam_links_app_id, steam_workshop_shown, SteamLinkKind, SteamLinksGame, STEAM_LINK_KINDS,
};

/// The type of [`STEAM_LINK_FOCUS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteamLinkFocus {
    pub links: &'static str,
    pub store: &'static str,
    pub workshop: &'static str,
    pub pcgamingwiki: &'static str,
    pub guides: &'static str,
}

impl SteamLinkFocus {
    /// `STEAM_LINK_FOCUS[kind]`.
    pub const fn of(&self, kind: SteamLinkKind) -> &'static str {
        match kind {
            SteamLinkKind::Store => self.store,
            SteamLinkKind::Workshop => self.workshop,
            SteamLinkKind::Pcgamingwiki => self.pcgamingwiki,
            SteamLinkKind::Guides => self.guides,
        }
    }
}

/// Focus keys of the grid and its four squares.
pub const STEAM_LINK_FOCUS: SteamLinkFocus = SteamLinkFocus {
    links: "detail:steam-links",
    store: "detail:steam-link:store",
    workshop: "detail:steam-link:workshop",
    pcgamingwiki: "detail:steam-link:pcgamingwiki",
    guides: "detail:steam-link:guides",
};

/// A Steam game's links: its app id and the squares it shows, in grid order (`None`: none, no grid).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamLinks {
    pub app_id: i64,
    pub kinds: Vec<SteamLinkKind>,
}

/// The links a game shows: Steam games with a Steam app id only (a paired host's too). Workshop shows only when Steam
/// said the app has one (not known yet or none: left out); the other three always show.
pub fn steam_links_of<G: SteamLinksGame + ?Sized>(game: &G) -> Option<SteamLinks> {
    let app_id = steam_links_app_id(game)?;
    let workshop = steam_workshop_shown(game);
    Some(SteamLinks {
        app_id,
        kinds: STEAM_LINK_KINDS
            .into_iter()
            .filter(|kind| *kind != SteamLinkKind::Workshop || workshop)
            .collect(),
    })
}

/// The squares a game shows ('store|workshop|...'), for the action bar's fit check; '' without the grid.
pub fn present_steam_links<G: SteamLinksGame + ?Sized>(game: &G) -> String {
    steam_links_of(game)
        .map(|links| {
            links
                .kinds
                .iter()
                .map(SteamLinkKind::as_str)
                .collect::<Vec<_>>()
                .join("|")
        })
        .unwrap_or_default()
}

/// Scroll step of the viewer's page: D-pad up / down (repeats while held).
pub const WEB_VIEWER_LINE_STEP: f64 = 160.0;
/// The same for a right-stick flick (a screenful): the share of the window's height it scrolls.
pub const WEB_VIEWER_PAGE_SHARE: f64 = 0.8;
