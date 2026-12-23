//! Whether the Library shows a game's card on a tab. The port of state/libraryShown.ts.

use super::library::LIBRARY_STORE;
use super::peerparty::lan_party_ids_now;
use super::settings::current_settings;
use super::streaming::STREAMING_STORE;
use super::ui::LibraryFilters;
use crate::lib::library_filter::{tab_shows_game, LibrarySources, TabCardFilters};

/// Whether the Library, on a tab with the filters of `view`, shows the card of game `game_id`: the grid's own
/// filtering (lib/library_filter.rs tab_shows_game) over this PC's games, the paired hosts' and the Library settings
/// (Show hidden / uninstalled games, host games, duplicates). A game page's developer, publisher and genre / tag
/// buttons ask it before they focus the game's card (state/library_tabs.rs toggle_tab_choice).
pub fn library_shows_game(game_id: &str, view: &LibraryFilters) -> bool {
    let library = LIBRARY_STORE.get_state();
    let streaming = STREAMING_STORE.get_state();
    let settings = current_settings();
    tab_shows_game(
        game_id,
        &LibrarySources {
            games: &library.games,
            remote: streaming.remote.as_deref(),
            platforms_by_id: &library.platforms_by_id,
            show_uninstalled: settings.library.show_uninstalled,
            show_hidden: settings.library.show_hidden,
            show_host_games: settings.streaming.show_host_games,
            show_duplicates: settings.library.show_duplicates,
        },
        &TabCardFilters {
            query: view.query.clone(),
            platforms: view.platforms.clone(),
            stores: view.stores.clone(),
            genres: view.genres.clone(),
            tags: view.tags.clone(),
            eras: view.eras.clone(),
            sizes: view.sizes.clone(),
            hltb: view.hltb.clone(),
            difficulty: view.difficulty.clone(),
            reviews: view.reviews.clone(),
            controls: view.controls.clone(),
            players: view.players.clone(),
            online: view.online.clone(),
            hidden: view.hidden,
            favorites: view.favorites,
            recomp: view.recomp,
            developers: view.developers.clone(),
            publishers: view.publishers.clone(),
            custom: view.custom.clone(),
            custom_filters: settings.library.custom_filters.clone(),
            lan_party: lan_party_ids_now(&view.players).map(|ids| ids.iter().cloned().collect()),
        },
    )
}
