//! The Library, PlayOut's main view: the port of Library.tsx. Its header row and the buttons of its bands, which were in
//! the same file, are in the private submodule [`header`].

mod header;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::api::OpenFoldersOptions;
use playout_shared::translate_vars;
use playout_shared::types::{Game, LibraryScrollPosition, PlatformKind};

use self::header::{ImportButton, LibraryHeader, PowerButton};
use super::keys::{
    tab_focus_key, CATEGORY_KEY, GRID_KEY, HEADER_KEY, LIBRARY_KEY, LIBRARY_ROW, SEARCH_KEY,
    SETTINGS_TAB_KEY, SORT_KEY, TABS_KEY,
};
use super::library_grid::{grid_is_restoring, LibraryGrid};
use super::settings_tab::SettingsTab;
use super::tab_strip::TabStrip;
use crate::api::client::api;
use crate::components::button_hints::{ButtonHints, Hint, HintButton};
use crate::cx;
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::hooks::use_active_players_refresh::use_active_players_refresh;
use crate::hooks::use_hltb_times_refresh::use_hltb_times_refresh;
use crate::i18n::{use_t, T};
use crate::input::actions::{ActionHandler, ActionHandlers, ButtonAction};
use crate::input::focus::{
    does_focusable_exist, get_current_focus_key, is_focus_within, press_enter, release_enter,
    set_focus, use_focusable, FocusContext, UseFocusableConfig,
};
use crate::lib::controls::library_controls_filters;
use crate::lib::copies::CopyGroup;
use crate::lib::custom_filters::custom_filter_names;
use crate::lib::focus_keys::{card_focus_key, parse_card_focus_key};
use crate::lib::library::{hidden_games, visible_games, GameVisibility};
use crate::lib::library_filter::{
    every_copy_of, filter_tab_groups, has_recomp, tab_groups_of, tab_pool_of, FilteredTabGroups,
    TabCardFilters,
};
use crate::lib::library_folders::{filter_folders, missing_folders_message, FilterFolders};
use crate::lib::library_sections::library_sections;
use crate::lib::library_tabs::{platform_label_of, strip_tabs, MAX_LIBRARY_TABS_UI};
use crate::lib::library_view::{
    game_difficulty_of, sort_library, step_tab, DownloadRanks, LibrarySort, LIBRARY_SETTINGS_TAB,
};
use crate::lib::local_multiplayer::is_peer_party_choice;
use crate::lib::platform_filters::library_platform_filters;
use crate::lib::popup_openers::{focus_card_in_row, open_popup};
use crate::lib::release_eras::library_release_eras;
use crate::lib::steam_tags::library_tag_filters;
use crate::lib::store_filters::{library_store_filters, platform_kind_of};
use crate::lib::streaming::{host_games_shown, with_remote_games};
use crate::react::*;
use crate::rt;
use crate::spatial;
use crate::state::custom_filters::use_custom_filters;
use crate::state::downloads::{downloading_key_ids, use_downloading_key};
use crate::state::favorite::toggle_focused_favorite;
use crate::state::library::use_library_store;
use crate::state::library_tabs::{
    activate_tab, add_tab, delete_tab, library_tab_defs, remember_position, remember_scroll,
    update_active_tab,
};
use crate::state::peerparty::use_lan_party_ids;
use crate::state::settings::use_settings_store;
use crate::state::streaming::use_streaming_store;
use crate::state::ui::{
    use_modal_open, use_ui_store, LibraryFiltersPatch, Modal, ToastKind, UI_STORE,
};
use crate::store::Shared;

/// The view's button hints, built for the language shown (a constant would keep the language it loaded in). The
/// Settings tab has no grid, search field or pills, so only the view's own buttons are offered there.
fn library_hints(t: &T, on_settings: bool) -> Vec<Hint> {
    let hint = |button: HintButton, key: &str| Hint {
        button,
        label: t.t(key),
    };
    let own = [
        hint(HintButton::Start, "library.hints.settings"),
        hint(HintButton::A, "library.hints.select"),
    ];
    if on_settings {
        return own.into();
    }
    let mut hints = vec![
        hint(HintButton::Rs, "library.hints.section"),
        hint(HintButton::Lt, "library.hints.sort"),
        hint(HintButton::Rt, "library.hints.filters"),
        hint(HintButton::X, "library.hints.favourite"),
        hint(HintButton::Y, "library.hints.options"),
        hint(HintButton::Select, "library.hints.search"),
    ];
    hints.extend(own);
    hints
}

/// One entry of the handlers for `use_action_handlers`.
fn on_button(
    button: ButtonAction,
    handler: impl Fn() -> bool + 'static,
) -> (ButtonAction, ActionHandler) {
    (button, Rc::new(move |_, _| handler()))
}

/// The most times (16 ms apart) the focus recovery waits for a grid that is putting its scroll back.
const MAX_RESTORE_WAITS: u32 = 60;

/// Wait for what a zero timeout waited for in the original: the focus moves already asked for are made and reported.
///
/// PORT-NOTE: a focus move measures in the page first, and so does a grid that puts its scroll back and then focuses its
/// card itself; in the original both were over before any timeout ran.
async fn focus_settled() {
    rt::zero_timeout().await;
    let mut waits = 0;
    while grid_is_restoring() && waits < MAX_RESTORE_WAITS {
        rt::sleep_ms(16).await;
        waits += 1;
    }
    spatial::idle().await;
}

/// What the cards and their order are made of (the dependencies of [`shown_cards`]).
#[derive(Clone, PartialEq)]
struct ShownInput {
    tab_groups: Shared<Vec<Rc<CopyGroup>>>,
    tab_pool: Shared<Vec<Game>>,
    filters: TabCardFilters,
    sort: LibrarySort,
    sort_reversed: bool,
    playable_first: bool,
    downloading_key: String,
}

/// The cards shown, in order, and what the header, the grid and the sections need to know about them.
#[derive(Clone)]
struct ShownCards {
    shown: Shared<Vec<Game>>,
    /// The number of copies each card stands for, when more than one.
    copies: Shared<HashMap<String, usize>>,
    /// The card that stands for each copy.
    shown_of: Shared<HashMap<String, String>>,
    downloading: Option<Shared<DownloadRanks>>,
    progress_of: Shared<HashMap<String, String>>,
    /// Each card's size, release time and so on, for the sections (`kept` is taken out).
    values: Shared<FilteredTabGroups<Rc<CopyGroup>>>,
}

fn shown_cards(input: &ShownInput) -> ShownCards {
    let mut values = filter_tab_groups(&input.tab_groups, &input.tab_pool, &input.filters);
    let kept = std::mem::take(&mut values.kept);
    let mut copies = HashMap::new();
    let mut owners = HashMap::new();
    for group in &kept {
        if group.copies.len() > 1 {
            copies.insert(group.game.id.clone(), group.copies.len());
        }
        for copy in &group.copies {
            owners.insert(copy.id.clone(), group.game.id.clone());
        }
    }
    // Each download's card (a copy's download moves the card that stands for its game), first place kept; a card
    // whose own id is not the one downloading (another copy) reads its bar by that copy's id (progress_of).
    let mut downloading = DownloadRanks::new();
    let mut progress_of = HashMap::new();
    for (rank, id) in downloading_key_ids(&input.downloading_key)
        .into_iter()
        .enumerate()
    {
        let card = owners.get(&id).unwrap_or(&id).clone();
        downloading.entry(card.clone()).or_insert(rank);
        if card != id {
            progress_of.entry(card).or_insert(id);
        }
    }
    let downloading = input.playable_first.then(|| Shared::new(downloading));
    let games: Vec<Game> = kept.iter().map(|group| group.game.clone()).collect();
    let shown = sort_library(
        &games,
        input.sort,
        Some(input.sort_reversed),
        Some(&|game: &Game| values.size_of_group.get(&game.id).copied()),
        Some(&|game: &Game| values.release_of_group.get(&game.id).copied()),
        Some(input.playable_first),
        Some(&|game: &Game| values.players_of_group.get(&game.id).copied()),
        Some(&|game: &Game| values.reviews_of_group.get(&game.id).cloned()),
        Some(&|game: &Game| {
            values
                .difficulty_of_group
                .get(&game.id)
                .cloned()
                .unwrap_or_else(|| game_difficulty_of(game))
        }),
        Some(&|game: &Game| values.hltb_of_group.get(&game.id).copied()),
        downloading.as_deref(),
    );
    ShownCards {
        shown: Shared::new(shown),
        copies: Shared::new(copies),
        shown_of: Shared::new(owners),
        downloading,
        progress_of: Shared::new(progress_of),
        values: Shared::new(values),
    }
}

/// Open the folders of the games the Platform / PC filters pick; what could not be opened is said in a toast.
fn open_filter_folders(
    target: Option<FilterFolders>,
    recompilations: bool,
    tab_pool: Shared<Vec<Game>>,
    roms_root: Option<String>,
    t: T,
) {
    let toast = |text: &str, kind: ToastKind| {
        UI_STORE.toast(text, Some(kind), None);
    };
    let Some(target) = target.filter(|target| !target.folders.is_empty() || recompilations) else {
        toast(&t.t("library.folders.none"), ToastKind::Info);
        return;
    };
    rt::spawn_detached(async move {
        let options = OpenFoldersOptions {
            recompilations: Some(recompilations),
        };
        let result = match api().open_folders(&target.folders, Some(options)).await {
            Ok(result) => result,
            Err(_) => {
                toast(&t.t("library.folders.failed"), ToastKind::Error);
                return;
            }
        };
        let (opened, missing) = (result.opened.len(), result.missing);
        // The games' folders are gone (moved by hand, a drive disconnected): say which, and advice that fits them.
        if opened == 0 && !missing.is_empty() {
            toast(
                &missing_folders_message(&missing, &tab_pool, roms_root.as_deref()),
                ToastKind::Error,
            );
        } else if opened == 0 {
            toast(&t.t("library.folders.none"), ToastKind::Info);
        } else if target.more > 0 {
            toast(
                &t.tv(
                    "library.folders.openedMore",
                    translate_vars! { "count" => opened, "more" => target.more },
                ),
                ToastKind::Info,
            );
        } else if !missing.is_empty() {
            toast(
                &t.tv(
                    "library.folders.opened",
                    translate_vars! { "count" => opened },
                ),
                ToastKind::Info,
            );
        }
    });
}

/// The Library, PlayOut's main (and only full-screen) view (design: the reference library grid). PlayOut opens on it, on
/// the tab the user was on last (state/library_tabs.rs restore_library_tabs). A navy tab band (Settings, All Games + one
/// tab per platform, LB/RB or Q/E switch), the game count header with the live search field, Playable first, the download
/// queue button, sort and category pills, a windowed six-column cover grid, and a navy bottom band with Library Import
/// (the Add Games modal, where stores are signed in and out) and the button hints. The header's X removes the shown tab
/// and the Power button right of it opens the Quick panel (its power menu: Exit PlayOut, sleep, restart...). The Settings
/// tab swaps the header and grid for the Settings menu (SettingsTab). There is nothing behind the view: B / Escape at its
/// top level does nothing. Filters and the per-tab focused card live in the ui store.
#[component]
pub fn LibraryScreen() -> Element {
    let t = use_t();
    let games = use_library_store(|s| s.games.clone());
    let platforms = use_library_store(|s| s.platforms.clone());
    let platforms_by_id = use_library_store(|s| s.platforms_by_id.clone());
    // Only the settings the game lists read: a saved tab or position (every filter pick, search keystroke and card rest)
    // must not recompute the whole library.
    let visibility = use_settings_store(|s| {
        let library = s.settings.as_deref().map(|settings| &settings.library);
        GameVisibility {
            show_uninstalled: library.is_none_or(|library| library.show_uninstalled),
            show_hidden: library.is_some_and(|library| library.show_hidden),
        }
    });
    let show_duplicates = use_settings_store(|s| {
        s.settings
            .as_deref()
            .is_some_and(|settings| settings.library.show_duplicates)
    });
    // One cover size for every tab (Settings > Library > Cover size); followed by both windows like other ui settings.
    let cover_scale = use_settings_store(|s| {
        s.settings
            .as_deref()
            .map_or(1.0, |settings| settings.ui.library_cover_scale)
    });
    // Settings > Library "Icons for tabs": the tabs show their filters' icons instead of their names.
    // Always icon bubbles: the words/icons choice is no longer offered, and a saved "words" from before is not followed.
    let tab_icons = true;
    let filters = use_ui_store(|s| s.library.clone());
    let modal_open = use_modal_open();
    let settings_modal_open = use_ui_store(|s| {
        s.settings_modals_mounted > 0
            || s.modals
                .iter()
                .any(|open| matches!(open.modal, Modal::Settings { .. }))
    });
    let active = !modal_open;

    // The paired hosts' games this PC does not have (Streaming): shown even with show_uninstalled off (Settings >
    // Streaming has its own switch), never under Filters > Hidden (they cannot be hidden from this PC). This PC's own
    // uninstalled copy of a game a host can stream counts too (lib/streaming.rs local_on_host).
    let remote = use_streaming_store(|s| s.remote.clone());
    let show_host_games = use_settings_store(|s| {
        s.settings
            .as_deref()
            .is_none_or(|settings| settings.streaming.show_host_games)
    });
    let visible = use_memo_with(
        (games.clone(), visibility, remote, show_host_games),
        |(games, visibility, remote, show_host_games)| {
            let remote_shown = host_games_shown(games, remote.as_deref(), *show_host_games);
            Shared::new(with_remote_games(
                &visible_games(games, Some(*visibility)),
                &remote_shown,
            ))
        },
    );
    let hidden_list = use_memo_with((games.clone(), visibility), |(games, visibility)| {
        Shared::new(hidden_games(games, Some(*visibility)))
    });
    // Filters > Hidden swaps what the tab, genre and search filters apply to.
    let pool = if filters.hidden {
        hidden_list.clone()
    } else {
        visible
    };
    // The user's tabs (Settings > Library), each named by its filters; none until App made them on the first run.
    let defs = use_settings_store(|s| {
        s.settings
            .as_deref()
            .and_then(|settings| settings.ui.library_tabs.clone())
    });
    // The user's own filters (Filters > Custom): their names name a tab that picks them.
    let custom_filters = use_custom_filters();
    let tabs = use_memo_with(
        (defs, platforms_by_id.clone(), custom_filters.clone()),
        |(defs, platforms_by_id, custom_filters)| {
            let platform_label = platform_label_of(platforms_by_id.iter());
            let custom_name = custom_filter_names(custom_filters);
            Rc::new(strip_tabs(
                defs.as_deref().unwrap_or_default(),
                &*platform_label,
                Some(&custom_name),
            ))
        },
    );
    let tab_count = tabs.len().saturating_sub(1);
    // A tab that went away (removed in Settings) falls back to the first of the user's tabs.
    let tab = if tabs.iter().any(|entry| entry.id == filters.tab) {
        filters.tab.clone()
    } else {
        tabs.get(1).map_or_else(
            || LIBRARY_SETTINGS_TAB.to_string(),
            |entry| entry.id.clone(),
        )
    };
    let on_settings = tab == LIBRARY_SETTINGS_TAB;
    // The Active Players sort shown (any tab): its counts are read from SteamCharts now and hourly while it stays.
    use_active_players_refresh(!on_settings && filters.sort == LibrarySort::Players);
    // The H.L.T.B. sort shown (any tab): games without a time are looked up now and every 30 min while it stays.
    use_hltb_times_refresh(!on_settings && filters.sort == LibrarySort::Hltb);
    let tag_options = use_memo_with(pool.clone(), |pool| library_tag_filters(pool));
    let kind_of = use_memo_with(platforms_by_id.clone(), |platforms_by_id| {
        platform_kind_of(platforms_by_id)
    });
    let store_options = use_memo_with((pool.clone(), platforms_by_id.clone()), |(pool, _)| {
        library_store_filters(pool, &kind_of)
    });
    let era_options = use_memo_with(pool.clone(), |pool| library_release_eras(pool));
    // Filters > Controls: the choices with games (the others, Touch today, are not offered).
    let controls_options = use_memo_with(pool.clone(), |pool| library_controls_filters(pool));
    // Filters > Platform: the consoles and other systems with games (stores are below its line, store_filters.rs).
    let platform_options = use_memo_with(
        (pool.clone(), platforms, platforms_by_id.clone()),
        |(pool, platforms, platforms_by_id)| {
            let label = platform_label_of(platforms_by_id.iter());
            library_platform_filters(pool, platforms, |id: &str| label(id))
        },
    );
    // Filters > Platform's systems and stores narrow the games before the same game's copies collapse into one card
    // (lib/copies.rs), so an Epic tab shows the Epic copy of a game owned on Epic and Steam; Filters > Favorites then
    // keeps the games any copy of which is a favourite.
    // Grouped before the search and genre filters, which then keep a group when any copy matches: a filter must
    // not change which copy stands for the game, nor its count or merged play facts.
    // The filtering steps are lib/library_filter.rs's (a game page asks it whether a card shows: tab_shows_game).
    let tab_pool = use_memo_with(
        (
            pool,
            filters.platforms.clone(),
            filters.stores.clone(),
            platforms_by_id.clone(),
        ),
        |(pool, platforms, stores, _)| Shared::new(tab_pool_of(pool, platforms, stores, &kind_of)),
    );
    // The header's folder button: the folders holding the games the Platform / PC filters pick (no button without one).
    let roms_root = use_settings_store(|s| {
        s.settings
            .as_deref()
            .and_then(|settings| settings.library.roms_root.clone())
    });
    let folder_target = use_memo_with(
        (
            tab_pool.clone(),
            filters.platforms.clone(),
            filters.stores.clone(),
            filters.recomp,
            platforms_by_id.clone(),
            roms_root.clone(),
        ),
        |(tab_pool, platforms, stores, recomp, _, roms_root)| {
            if platforms.is_empty() && stores.is_empty() {
                // Filters > Recompilations alone: the Recompilations folder only (the core adds it), no game's folder.
                return recomp.then(|| FilterFolders {
                    folders: Vec::new(),
                    more: 0,
                });
            }
            let systems: Vec<String> = platforms
                .iter()
                .filter(|id| kind_of(id) == Some(PlatformKind::System))
                .cloned()
                .collect();
            Some(filter_folders(tab_pool, &systems, roms_root.as_deref()))
        },
    );
    let on_open_folders = use_callback({
        let (target, recomp) = (folder_target.clone(), filters.recomp);
        let (tab_pool, t) = (tab_pool.clone(), t.clone());
        move |_: ()| {
            open_filter_folders(
                target.clone(),
                recomp,
                tab_pool.clone(),
                roms_root.clone(),
                t.clone(),
            )
        }
    });

    // A host game never groups with this PC's copies: the core already dropped the host games this PC has.
    // One card per game (lib/copies.rs: the copy with a recompilation, else Steam > GOG > Epic > PS3 > PS2 > GameCube >
    // Xbox 360 > Xbox > the other PC stores; ROMs of other systems always have a card each), except while searching or
    // with Filters > Platform / PC on: then every copy has its own card, so the PS2 and the Xbox copy can both be found.
    let every_copy = every_copy_of(&filters.query, &filters.platforms, &filters.stores);
    // Local Multiplayer > L.A.N. Party and PeerParty: the core's list of the games PeerParty is offered for, asked
    // only while either is on.
    let installed_count =
        use_library_store(|s| s.games.iter().filter(|game| game.installed).count());
    let lan_party = use_lan_party_ids(
        filters.players.iter().any(|id| is_peer_party_choice(id)),
        installed_count,
    );
    let tab_groups = use_memo_with(
        (tab_pool.clone(), every_copy, show_duplicates),
        |(tab_pool, every_copy, show_duplicates)| {
            let groups: Vec<Rc<CopyGroup>> = tab_groups_of(tab_pool, *every_copy, *show_duplicates)
                .into_iter()
                .map(Rc::new)
                .collect();
            Shared::new(groups)
        },
    );
    // The games being downloaded and the waiting install queue (state/downloads.rs), in the queue's order: with the
    // playable-first button on they lead the list as its Downloads part. The key changes only when a download starts,
    // ends, pauses or fails, or the queue's order changes, never on a progress tick.
    let downloading_key = use_downloading_key();
    let ShownCards {
        shown,
        copies,
        shown_of,
        downloading,
        progress_of,
        values,
    } = use_memo_with(
        ShownInput {
            tab_groups: tab_groups.clone(),
            tab_pool,
            filters: TabCardFilters {
                query: filters.query.clone(),
                platforms: filters.platforms.clone(),
                stores: filters.stores.clone(),
                genres: filters.genres.clone(),
                tags: filters.tags.clone(),
                eras: filters.eras.clone(),
                sizes: filters.sizes.clone(),
                hltb: filters.hltb.clone(),
                difficulty: filters.difficulty.clone(),
                reviews: filters.reviews.clone(),
                controls: filters.controls.clone(),
                players: filters.players.clone(),
                online: filters.online.clone(),
                hidden: filters.hidden,
                favorites: filters.favorites,
                recomp: filters.recomp,
                developers: filters.developers.clone(),
                publishers: filters.publishers.clone(),
                custom: filters.custom.clone(),
                custom_filters: custom_filters.to_vec(),
                lan_party: lan_party.as_deref().cloned(),
            },
            sort: filters.sort,
            sort_reversed: filters.sort_reversed,
            playable_first: filters.playable_first,
            downloading_key,
        },
        shown_cards,
    );
    let sections = use_memo_with(
        (
            shown.clone(),
            values,
            downloading,
            filters.sort,
            filters.playable_first,
        ),
        |(shown, values, downloading, sort, playable_first)| {
            Shared::new(library_sections(
                shown,
                *sort,
                None,
                Some(&|game: &Game| values.size_of_group.get(&game.id).copied()),
                Some(&|game: &Game| values.release_of_group.get(&game.id).copied()),
                *playable_first,
                Some(&|game: &Game| values.players_of_group.get(&game.id).copied()),
                Some(&|game: &Game| values.reviews_of_group.get(&game.id).cloned()),
                Some(&|game: &Game| {
                    values
                        .difficulty_of_group
                        .get(&game.id)
                        .cloned()
                        .unwrap_or_else(|| game_difficulty_of(game))
                }),
                Some(&|game: &Game| values.hltb_of_group.get(&game.id).copied()),
                downloading.as_deref(),
            ))
        },
    );
    // What Filters > Favorites would show on this tab.
    let favorite_count = use_memo_with(tab_groups.clone(), |groups| {
        groups.iter().filter(|group| group.game.favorite).count()
    });
    // What Filters > Recompilations would show on this tab.
    let recomp_count = use_memo_with(tab_groups.clone(), |groups| {
        groups.iter().filter(|group| has_recomp(group)).count()
    });
    // What each of Filters > Custom's filters would show on this tab (a card any copy of which is in it).
    let custom_counts = use_memo_with(
        (custom_filters, tab_groups),
        |(custom_filters, tab_groups)| {
            custom_filters
                .iter()
                .map(|filter| {
                    let ids: HashSet<&str> = filter.game_ids.iter().map(String::as_str).collect();
                    let count = tab_groups
                        .iter()
                        .filter(|group| {
                            ids.contains(group.game.id.as_str())
                                || group.copies.iter().any(|c| ids.contains(c.id.as_str()))
                        })
                        .count();
                    (filter.id.clone(), count)
                })
                .collect::<HashMap<String, usize>>()
        },
    );
    // The tab's remembered card, read once per tab: the grid uses it on mount, and subscribing to the
    // store's library_focus would re-render the whole view on every card focus. A remembered copy that another
    // copy now stands for (Preferred Copy changed) resolves to that card.
    // per tab only (see above)
    let initial_game_id = use_memo_with(tab.clone(), |tab| {
        let remembered = UI_STORE
            .get_state()
            .library_focus
            .get(tab)
            .cloned()
            .filter(|id| !id.is_empty())?;
        Some(shown_of.get(&remembered).cloned().unwrap_or(remembered))
    });
    // The tab's scroll, read once per tab like the card above (a remembered copy resolves the same way).
    let initial_scroll = use_memo_with(tab.clone(), |tab| {
        let saved = UI_STORE.get_state().library_scroll.get(tab).cloned()?;
        Some(LibraryScrollPosition {
            game_id: shown_of
                .get(&saved.game_id)
                .cloned()
                .unwrap_or(saved.game_id),
            offset: saved.offset,
        })
    });

    let empty = shown.is_empty();

    // The view is a focus boundary (directional moves never leave it). Its preferred child is the grid, or the accounts
    // panel while the Settings tab is active.
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(LIBRARY_KEY.to_string()),
        is_focus_boundary: Some(true),
        track_children: Some(true),
        preferred_child_focus_key: Some(
            if on_settings {
                SETTINGS_TAB_KEY
            } else {
                GRID_KEY
            }
            .to_string(),
        ),
        ..Default::default()
    });

    // Focus recovery whenever the view becomes interactive: at start, and after a modal closed over a card that
    // vanished with it (hidden or removed from the Play menu), nothing else moves focus into the view. The
    // boundary resolves to the grid's remembered or first card, or to the search field when the grid is empty.
    // The Settings tab is left out: its Settings menu seeds and recovers its own focus (SettingsTab), and a second
    // seed from here would race it.
    use_effect_with((active, empty), |&(active, empty)| {
        if !active {
            return no_cleanup();
        }
        // Deferred past the grid's own initial focus (the engine's set_focus resolves later): checked
        // synchronously here, the two moves would race.
        let task = rt::spawn_detached(async move {
            focus_settled().await;
            if UI_STORE.get_state().library.tab == LIBRARY_SETTINGS_TAB {
                return;
            }
            let current = get_current_focus_key().filter(|key| !key.is_empty());
            if !current.is_some_and(|key| does_focusable_exist(&key))
                || !is_focus_within(LIBRARY_KEY)
            {
                // An empty grid mounted earlier has no card to land on (the last hidden game was just shown again).
                set_focus(if empty { SEARCH_KEY } else { LIBRARY_KEY });
            }
        });
        cleanup(move || task.cancel())
    });

    // A game page's chip opened this view filtered by it (UI_STORE.show_in_library): its card takes focus once the view
    // is interactive. Declared after the recovery above, so this runs after it (the recovery would land on the first card
    // of the new list; a grid already mounted on this tab does not read its remembered card again).
    let focus_request = use_ui_store(|s| s.library_focus_request.clone());
    use_effect_with(
        (active, focus_request, shown_of.clone()),
        |(active, focus_request, shown_of)| {
            let Some(request) = focus_request.clone().filter(|_| *active) else {
                return no_cleanup();
            };
            let shown_of = shown_of.clone();
            let task = rt::spawn_detached(async move {
                focus_settled().await;
                // The recovery above goes on at the same moment: the focus move it may ask for comes first, else its
                // card's focus would call off the jump to the requested one.
                focus_settled().await;
                UI_STORE.clear_library_focus_request();
                let id = shown_of
                    .get(&request.game_id)
                    .cloned()
                    .unwrap_or(request.game_id);
                let key = card_focus_key(LIBRARY_ROW, &id);
                if does_focusable_exist(&key) {
                    set_focus(&key);
                } else {
                    focus_card_in_row(LIBRARY_ROW, &id);
                }
            });
            cleanup(move || task.cancel())
        },
    );

    // A focused card that left the grid while the view stayed interactive (un-favourited under Filters > Favorites,
    // another copy chosen as the preferred one): focus the card that now stands for the game, or the one that took
    // its place, instead of leaving focus on an unmounted key.
    // A tab switch re-mounts the grid, which focuses the tab's remembered card itself: not a vanished card.
    let mut previous_shown = use_ref(|| (tab.clone(), shown.clone()));
    use_effect_with(
        (tab.clone(), shown.clone(), shown_of.clone(), active),
        move |(tab, shown, shown_of, active)| {
            let (before_tab, before_shown) = previous_shown.cloned();
            previous_shown.set((tab.clone(), shown.clone()));
            if !*active || before_shown == *shown || before_tab != *tab {
                return no_cleanup();
            }
            let vanished = get_current_focus_key();
            let Some(card) = parse_card_focus_key(vanished.as_deref()) else {
                return no_cleanup();
            };
            if card.row_id != LIBRARY_ROW || shown.iter().any(|game| game.id == card.game_id) {
                return no_cleanup();
            }
            let index = before_shown
                .iter()
                .position(|game| game.id == card.game_id)
                .unwrap_or(0);
            let next: Option<String> = shown_of.get(&card.game_id).cloned().or_else(|| {
                shown
                    .get(index.min(shown.len().saturating_sub(1)))
                    .map(|game| game.id.clone())
            });
            // After the grid's commit, so the card is registered; and only while focus is still on the vanished card
            // (something else may have moved it meanwhile).
            let task = rt::spawn_detached(async move {
                focus_settled().await;
                if get_current_focus_key() != vanished {
                    return;
                }
                let Some(next) = next else {
                    set_focus(SEARCH_KEY);
                    return;
                };
                let key = card_focus_key(LIBRARY_ROW, &next);
                if does_focusable_exist(&key) {
                    set_focus(&key);
                } else if !focus_card_in_row(LIBRARY_ROW, &next) {
                    set_focus(SEARCH_KEY);
                }
            });
            cleanup(move || task.cancel())
        },
    );

    // ---- tabs: the grid re-mounts per tab and slides in from the side the new tab is on ---------------
    let mut slide = use_signal(|| 0_i32);
    // Focus follows a tab switch into the grid unless the user was on the tabs or header controls.
    let mut grid_auto_focus = use_signal(|| true);
    let select_tab = use_callback({
        let (tabs, tab) = (tabs.clone(), tab.clone());
        move |next: String| {
            if next == tab {
                return;
            }
            let from = tabs.iter().position(|entry| entry.id == tab);
            let to = tabs.iter().position(|entry| entry.id == next);
            let on_tabs = is_focus_within(TABS_KEY);
            slide.set(if to > from { 1 } else { -1 });
            // The header (search, sort pills) unmounts with the Settings tab, so a focus there cannot be kept across
            // a switch to it: the Settings menu takes the focus (its section list), as it does from a card (the
            // panel seeds itself whenever the focused control is gone, so it needs no flag).
            let keeps_header = next != LIBRARY_SETTINGS_TAB && is_focus_within(HEADER_KEY);
            grid_auto_focus.set(!(on_tabs || keeps_header));
            activate_tab(&next);
            // LB/RB (Q/E) while on the strip: the focus ring follows the underline to the new tab (every tab
            // button is mounted, so this resolves at once); a click already focused the tab, so it is a no-op.
            if on_tabs {
                set_focus(&tab_focus_key(&next));
            }
        }
    });
    let step = use_callback({
        let (tabs, tab) = (tabs.clone(), tab.clone());
        move |delta: i32| -> bool {
            let next = step_tab(&tabs, &tab, delta);
            if next != tab {
                select_tab.call(next);
            }
            true
        }
    });

    // Down from the tabs while the Settings tab shows: into its menu (the section list).
    let down_into_settings = use_callback(|_: ()| -> bool {
        set_focus(SETTINGS_TAB_KEY);
        false
    });

    let focus_search = use_callback(|_: ()| set_focus(SEARCH_KEY));
    // View / '/': focus the search pill and activate it, so a gamepad gets the on-screen keyboard and a
    // keyboard the caret without a second press. The Settings tab has no search field: View does nothing there.
    let activate_search = move || -> bool {
        if on_settings {
            return true;
        }
        set_focus(SEARCH_KEY);
        rt::spawn_detached(async {
            spatial::idle().await;
            if get_current_focus_key().as_deref() != Some(SEARCH_KEY) {
                return;
            }
            press_enter();
            release_enter();
        });
        true
    };

    // Y (the cover menu) and Start (Settings) are App's. B has nothing to return to (the Library is PlayOut's only
    // screen) and the right stick is the grid's section jump, else it scrolls what is shown (input/stick_scroll.rs).
    use_action_handlers(
        [
            on_button(ButtonAction::Lb, move || step.call(-1)),
            on_button(ButtonAction::Rb, move || step.call(1)),
            on_button(ButtonAction::X, toggle_focused_favorite),
            on_button(ButtonAction::Select, activate_search),
            // LT / RT open the Sort / Filters menus where they are, without moving focus to the pills first, so
            // closing a menu returns to the card. The Settings tab has neither (no pill registered: nothing opens).
            on_button(ButtonAction::Lt, || {
                open_popup(SORT_KEY);
                true
            }),
            on_button(ButtonAction::Rt, || {
                open_popup(CATEGORY_KEY);
                true
            }),
        ]
        .into_iter()
        .collect::<ActionHandlers>(),
        Some(active),
    );

    let open_detail = use_callback(|game: Game| {
        UI_STORE.open_modal(Modal::Detail { game_id: game.id });
    });
    let on_card_focus = use_callback({
        let tab = tab.clone();
        move |game: Game| {
            remember_position(&tab, &game.id);
        }
    });
    let on_scroll_change = use_callback({
        let tab = tab.clone();
        move |position: Option<LibraryScrollPosition>| {
            remember_scroll(&tab, position);
        }
    });

    // ---- "+" adds a tab (All Games, Title A–Z, playable first) at the end; the X next to Filters removes the shown one
    let on_add_tab = use_callback({
        let t = t.clone();
        move |_: ()| {
            if library_tab_defs().len() >= MAX_LIBRARY_TABS_UI {
                UI_STORE.toast(
                    &t.tv(
                        "library.tabs.limit",
                        translate_vars! { "max" => MAX_LIBRARY_TABS_UI },
                    ),
                    Some(ToastKind::Info),
                    None,
                );
                return;
            }
            let on_tabs = is_focus_within(TABS_KEY);
            slide.set(1);
            grid_auto_focus.set(!on_tabs);
            if let Some(def) = add_tab(None, None) {
                if on_tabs {
                    set_focus(&tab_focus_key(&def.id));
                }
            }
        }
    });
    // The X asks first (Delete Tab, Yes / No); only Yes deletes the tab it was pressed on.
    let on_delete_tab = use_callback({
        let (tabs, t) = (tabs.clone(), t.clone());
        move |_: ()| {
            let id = UI_STORE.get_state().library.tab.clone();
            if id == LIBRARY_SETTINGS_TAB {
                return;
            }
            let name = tabs
                .iter()
                .find(|entry| entry.id == id)
                .map_or_else(|| t.t("library.tabs.thisTab"), |entry| entry.label.clone());
            UI_STORE.open_modal(Modal::Confirm {
                title: t.t("library.tabs.deleteTitle"),
                message: t.tv(
                    "library.tabs.deleteMessage",
                    translate_vars! { "name" => name },
                ),
                confirm_label: Some(t.t("library.tabs.yes")),
                cancel_label: Some(t.t("library.tabs.no")),
                danger: Some(true),
                option: None,
                on_confirm: Rc::new(move |_checked| {
                    let (mut slide, mut grid_auto_focus) = (slide, grid_auto_focus);
                    slide.set(1);
                    // The focus stays on the X, now the next tab's.
                    grid_auto_focus.set(false);
                    delete_tab(&id);
                }),
            });
        }
    });

    // Every change of the header is the shown tab's: kept with it between sessions (state/library_tabs.rs).
    // Picking the current sort again turns it around; another sort starts in its own direction.
    let on_sort = |sort: LibrarySort| {
        let state = UI_STORE.get_state();
        let current = &state.library;
        update_active_tab(if sort == current.sort {
            LibraryFiltersPatch {
                sort_reversed: Some(!current.sort_reversed),
                ..Default::default()
            }
        } else {
            LibraryFiltersPatch {
                sort: Some(sort),
                sort_reversed: Some(false),
                ..Default::default()
            }
        });
    };
    // The playable-first button: on and off, the sort and filters as they are.
    let on_playable_first = |_: ()| {
        update_active_tab(LibraryFiltersPatch {
            playable_first: Some(!UI_STORE.get_state().library.playable_first),
            ..Default::default()
        });
    };
    // Filters > Clear filters (> All): every choice of this tab off, a game page's developers and publishers too (the
    // search and sort stay); the tab is All Games then.
    let on_clear_filters = |_: ()| {
        update_active_tab(LibraryFiltersPatch {
            platforms: Some(Vec::new()),
            genres: Some(Vec::new()),
            tags: Some(Vec::new()),
            stores: Some(Vec::new()),
            eras: Some(Vec::new()),
            sizes: Some(Vec::new()),
            hltb: Some(Vec::new()),
            difficulty: Some(Vec::new()),
            reviews: Some(Vec::new()),
            controls: Some(Vec::new()),
            players: Some(Vec::new()),
            online: Some(Vec::new()),
            hidden: Some(false),
            favorites: Some(false),
            recomp: Some(false),
            developers: Some(Vec::new()),
            publishers: Some(Vec::new()),
            custom: Some(Vec::new()),
            ..Default::default()
        });
    };
    // `(value) => updateActiveTab({ field: value })`.
    macro_rules! patch {
        ($field:ident: $value:ty) => {
            |value: $value| {
                update_active_tab(LibraryFiltersPatch {
                    $field: Some(value),
                    ..Default::default()
                });
            }
        };
    }

    let body = if on_settings {
        // The Settings modal shows the same menu, with the same focus keys: the tab gives way while one is
        // mounted (open or closing).
        if settings_modal_open {
            rsx! {}
        } else {
            rsx! {
                SettingsTab { key: "{tab}", active, direction: slide() }
            }
        }
    } else {
        // Keyed on its own, so another tab mounts another grid while the header stays.
        let grid = rsx! {
            LibraryGrid {
                key: "{tab}",
                games: shown,
                platforms_by_id,
                initial_game_id,
                auto_focus: grid_auto_focus(),
                direction: slide(),
                on_open: open_detail,
                on_card_focus,
                on_empty: focus_search,
                copies,
                progress_of,
                sections,
                sort: filters.sort,
                sort_reversed: filters.sort_reversed,
                active,
                initial_scroll,
                on_scroll_change,
                cover_scale,
            }
        };
        rsx! {
            LibraryHeader {
                query: filters.query,
                on_query: patch!(query: String),
                playable_first: filters.playable_first,
                on_playable_first,
                on_open_folders: folder_target.is_some().then_some(on_open_folders),
                sort: filters.sort,
                sort_reversed: filters.sort_reversed,
                on_sort,
                platforms: filters.platforms,
                platform_options,
                on_platforms: patch!(platforms: Vec<String>),
                sizes: filters.sizes,
                on_sizes: patch!(sizes: Vec<String>),
                hltb: filters.hltb,
                on_hltb: patch!(hltb: Vec<String>),
                difficulty: filters.difficulty,
                on_difficulty: patch!(difficulty: Vec<String>),
                reviews: filters.reviews,
                on_reviews: patch!(reviews: Vec<String>),
                controls: filters.controls,
                controls_options,
                on_controls: patch!(controls: Vec<String>),
                players: filters.players,
                on_players: patch!(players: Vec<String>),
                online: filters.online,
                on_online: patch!(online: Vec<String>),
                tags: filters.tags,
                tag_options,
                on_tags: patch!(tags: Vec<String>),
                stores: filters.stores,
                store_options,
                on_stores: patch!(stores: Vec<String>),
                eras: filters.eras,
                era_options,
                on_eras: patch!(eras: Vec<String>),
                hidden: filters.hidden,
                on_hidden: patch!(hidden: bool),
                hidden_count: hidden_list.len(),
                favorites: filters.favorites,
                on_favorites: patch!(favorites: bool),
                favorite_count,
                recomp: filters.recomp,
                on_recomp: patch!(recomp: bool),
                recomp_count,
                developers: filters.developers,
                on_developers: patch!(developers: Vec<String>),
                publishers: filters.publishers,
                on_publishers: patch!(publishers: Vec<String>),
                custom: filters.custom,
                on_custom: patch!(custom: Vec<String>),
                custom_counts,
                on_clear_filters,
                on_delete_tab,
                can_delete_tab: tab_count > 1,
            }
            {grid}
        }
    };

    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            div {
                "data-ref": "{focusable.node}",
                class: cx!("library-page", tab_icons.then_some("library-page--tab-icons")),
                div { class: "library__band",
                    TabStrip {
                        tabs: tabs.to_vec(),
                        active: tab,
                        on_select: select_tab,
                        on_add: on_add_tab,
                        shown: active,
                        icons: tab_icons,
                        on_down: on_settings.then_some(down_into_settings),
                        trailing: rsx! {
                            PowerButton {}
                        },
                    }
                }

                div { class: "library__body", {body} }

                div { class: "library__bar",
                    ImportButton {
                        on_press: move |_: ()| {
                            UI_STORE.open_modal(Modal::Addgames);
                        },
                    }
                }
                if active {
                    ButtonHints { hints: library_hints(&t, on_settings) }
                }
            }
        }
    }
}
