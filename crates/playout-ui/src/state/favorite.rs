//! Per-game actions of the Library and the cover menu. A game owned several times is one card (lib/copies.rs):
//! completed is written to every copy (the card reads "any copy", and a later change of the shown copy must not make
//! it disappear). A favourite is the one copy the user picked: it leaves its group and always has its own card. The
//! port of state/favorite.ts.

use futures::future::{self, Either};
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::translate_vars;
use playout_shared::types::{Game, GameUserDataPatch, GameUserPatch, Settings};

use super::library::{use_library_store, LIBRARY_STORE};
use super::settings::current_settings;
use super::streaming::{use_streaming_store, STREAMING_STORE};
use super::ui::{CoverMenu, ToastKind, UI_STORE};
use crate::api::client::api;
use crate::i18n::{t, tv};
use crate::input::actions::{layer_order, top_layer};
use crate::input::focus::{does_focusable_exist, get_current_focus_key, set_focus};
use crate::lib::copies::{copies_of, CopyOptions};
use crate::lib::focus_keys::parse_card_focus_key;
use crate::lib::library::{display_title, hidden_games, visible_games};
use crate::lib::log::{create_log, Log};
use crate::lib::popup_openers::focus_card_in_row;
use crate::lib::streaming::find_game;
use crate::react::use_memo_with;
use crate::rt;

const LOG: Log = create_log("favorite");

/// The Library's card row and view (screens/library/keys.rs), kept here to stay free of screen imports.
const LIBRARY_ROW: &str = "library";
const LIBRARY_KEY: &str = "library";

/// Every copy of a game, grouped the way the screens group their cards: among the visible games (or among the
/// hidden ones, for a game Filters > Hidden shows), so a hidden copy never joins a visible card's group.
pub fn copies_for(game_id: &str) -> Vec<Game> {
    let library = LIBRARY_STORE.get_state();
    let settings = current_settings();
    let settings: &Settings = &settings;
    let visible = visible_games(&library.games, Some(settings));
    let pool = if visible.iter().any(|g| g.id == game_id) {
        visible
    } else {
        hidden_games(&library.games, Some(settings))
    };
    copies_of(
        &pool,
        game_id,
        CopyOptions {
            show_duplicates: Some(settings.library.show_duplicates),
        },
    )
}

/// A paired host's game (`remote:` id) as the remote library shows it, or `None`.
fn remote_game(game_id: &str) -> Option<Game> {
    if !game_id.starts_with("remote:") {
        return None;
    }
    let streaming = STREAMING_STORE.get_state();
    let remote = streaming.remote.as_ref()?;
    remote.games.iter().find(|g| g.id == game_id).cloned()
}

/// Whether a game can be made a favourite here: any game of this PC; a paired host's game only while the favourites
/// sync is on (Settings › Streaming), as its favourite is the host's. `settings`: default the current ones.
pub fn can_favorite(game: &Game, settings: Option<&Settings>) -> bool {
    game.remote.is_none()
        || settings.map_or_else(
            || current_settings().streaming.sync_favorites,
            |settings| settings.streaming.sync_favorites,
        )
}

/// Whether a game is a favourite: any of its copies is (the rule its card and the X toggle follow). A paired host's
/// game: its host's favourite (the favourites sync).
pub fn is_favorite(game_id: &str) -> bool {
    match remote_game(game_id) {
        Some(remote) => remote.favorite,
        None => copies_for(game_id).iter().any(|c| c.favorite),
    }
}

/// Apply one patch to every copy of a game. Copies that were saved are applied locally even when another failed,
/// so the screen matches what is on disk; answers the first error after that.
async fn update_copies(
    game_id: &str,
    patch: impl Fn(&Game) -> Option<GameUserPatch>,
) -> ApiResult<()> {
    let client = api();
    let copies = copies_for(game_id);
    let updates = copies.iter().map(|copy| match patch(copy) {
        Some(change) => Either::Left(client.update_game(&copy.id, change)),
        None => Either::Right(future::ready(Ok(copy.clone()))),
    });
    let mut saved = Vec::new();
    let mut failure: Option<ApiError> = None;
    for result in future::join_all(updates).await {
        match result {
            Ok(game) => saved.push(game),
            Err(err) => {
                failure.get_or_insert(err);
            }
        }
    }
    if !saved.is_empty() {
        LIBRARY_STORE.apply_games(saved);
    }
    failure.map_or(Ok(()), Err)
}

fn failed(err: &ApiError) {
    LOG.error(format_args!("updateGame failed: {err}"));
    UI_STORE.toast(
        &t("state.favorite.updateFailed"),
        Some(ToastKind::Error),
        None,
    );
}

/// "Added Celeste to favourites" and the like: the text of `key` for `game`.
fn confirm(key: &str, game: &Game) {
    UI_STORE.toast(
        &tv(key, translate_vars! { "title" => display_title(game) }),
        Some(ToastKind::Success),
        None,
    );
}

/// The confirmation's text for a game that is now a favourite, or is one no longer.
fn favorite_key(favorite: bool) -> &'static str {
    if favorite {
        "state.favorite.added"
    } else {
        "state.favorite.removed"
    }
}

/// Toggle a game's favourite flag on the copy the card shows (a favourite always has its own card, lib/copies.rs:
/// favouriting a grouped card takes that copy out of the group, un-favouriting puts it back), apply the result
/// locally and confirm with a toast.
pub fn toggle_favorite(game_id: &str) {
    if let Some(remote) = remote_game(game_id) {
        toggle_remote_favorite(remote);
        return;
    }
    let Some(game) = LIBRARY_STORE.with(|s| s.by_id.get(game_id).cloned()) else {
        return;
    };
    let favorite = !game.favorite;
    rt::spawn_detached(async move {
        let change = GameUserPatch {
            favorite: Some(favorite),
            ..Default::default()
        };
        match api().update_game(&game.id, change).await {
            Ok(saved) => {
                LIBRARY_STORE.apply_game(saved);
                confirm(favorite_key(favorite), &game);
            }
            Err(err) => failed(&err),
        }
    });
}

/// A paired host's game: made a favourite or not on its host (the favourites sync); the remote library brings the
/// change back. Nothing while the sync is off here.
fn toggle_remote_favorite(game: Game) {
    if !can_favorite(&game, None) {
        return;
    }
    let favorite = !game.favorite;
    rt::spawn_detached(async move {
        match api().set_remote_favorite(&game.id, favorite).await {
            Ok(()) => confirm(favorite_key(favorite), &game),
            Err(err) => {
                LOG.error(format_args!("setRemoteFavorite failed: {err}"));
                let text = if err.message.is_empty() {
                    t("state.favorite.updateFailed")
                } else {
                    err.message
                };
                UI_STORE.toast(&text, Some(ToastKind::Error), None);
            }
        }
    });
}

/// Mark a game completed or not (on every copy).
pub fn toggle_completed(game_id: &str) {
    let Some(game) = LIBRARY_STORE.with(|s| s.by_id.get(game_id).cloned()) else {
        return;
    };
    let is_completed = |copy: &Game| copy.completed.unwrap_or(false);
    let completed = !copies_for(game_id).iter().any(is_completed);
    rt::spawn_detached(async move {
        let saved = update_copies(&game.id, |copy| {
            (is_completed(copy) != completed).then(|| GameUserPatch {
                completed: Some(completed),
                ..Default::default()
            })
        })
        .await;
        match saved {
            Ok(()) => confirm(
                if completed {
                    "state.favorite.completed"
                } else {
                    "state.favorite.notCompleted"
                },
                &game,
            ),
            Err(err) => failed(&err),
        }
    });
}

/// Show `chosen_id`'s copy for its game: set its preferred flag and clear the others'. Resolves to whether every
/// copy was saved, once the library holds the change, so the caller can focus the card that now stands for it.
pub async fn set_preferred_copy(chosen_id: &str) -> bool {
    let saved = update_copies(chosen_id, |copy| {
        let preferred = copy.id == chosen_id;
        (copy.user.preferred_copy.unwrap_or(false) != preferred).then(|| GameUserPatch {
            user: Some(GameUserDataPatch {
                // `null` clears it.
                preferred_copy: Some(preferred.then_some(true)),
                ..Default::default()
            }),
            ..Default::default()
        })
    })
    .await;
    if let Err(err) = &saved {
        failed(err);
    }
    saved.is_ok()
}

/// Reveal a game's files in Explorer: the installed copy's executable or ROM, else its install folder.
pub fn show_in_folder(game: &Game) {
    let target = game
        .exe_path
        .clone()
        .or_else(|| game.rom_path.clone())
        .filter(|path| !path.is_empty());
    let install_dir = game.install_dir.clone().filter(|dir| !dir.is_empty());
    rt::spawn_detached(async move {
        let shown = match (target, install_dir) {
            (Some(target), _) => api().show_item_in_folder(&target).await,
            (None, Some(dir)) => api().open_path(&dir).await,
            (None, None) => Err(ApiError::new("no install location")),
        };
        if let Err(err) = shown {
            LOG.error(format_args!("show in folder failed: {err}"));
            UI_STORE.toast(
                &t("state.favorite.folderFailed"),
                Some(ToastKind::Error),
                None,
            );
        }
    });
}

/// X in the Library: toggle the focused card's game; false (declined) when no card is focused.
pub fn toggle_focused_favorite() -> bool {
    let Some(card) = parse_card_focus_key(get_current_focus_key().as_deref()) else {
        return false;
    };
    let can = match remote_game(&card.game_id) {
        Some(remote) => can_favorite(&remote, None),
        None => LIBRARY_STORE.with(|s| s.by_id.contains_key(&card.game_id)),
    };
    if !can {
        return false;
    }
    toggle_favorite(&card.game_id);
    true
}

/// Y in the Library: open the options menu over the focused cover; false when no card is focused.
pub fn open_focused_cover_menu() -> bool {
    let focus_key = get_current_focus_key();
    let Some(card) = parse_card_focus_key(focus_key.as_deref()) else {
        return false;
    };
    // Host-only games (Streaming) have a menu too: Stream, Download and Details.
    let known = find_game(
        &card.game_id,
        &LIBRARY_STORE.get_state().by_id,
        STREAMING_STORE.get_state().remote.as_deref(),
    )
    .is_some();
    let Some(focus_key) = focus_key.filter(|_| known) else {
        return false;
    };
    UI_STORE.set_cover_menu(Some(CoverMenu {
        game_id: card.game_id,
        focus_key,
    }));
    true
}

/// Focus the first of `keys` that can take it: a mounted control, or a Library card the grid can bring into view
/// (it scrolls to an unmounted one, and resolves a copy it does not show to the copy that stands for the game).
/// Nothing found: the Library view itself (its remembered card). A
/// key that exists nowhere is never focused, so the D-pad cannot go dead.
pub fn focus_first(keys: &[Option<String>]) {
    for key in keys.iter().flatten().filter(|key| !key.is_empty()) {
        if does_focusable_exist(key) {
            set_focus(key);
            return;
        }
        let card = parse_card_focus_key(Some(key));
        if card.is_some_and(|card| {
            card.row_id == LIBRARY_ROW && focus_card_in_row(LIBRARY_ROW, &card.game_id)
        }) {
            return;
        }
    }
    if does_focusable_exist(LIBRARY_KEY) {
        set_focus(LIBRARY_KEY);
    }
}

/// Close the cover menu and give focus to `focus_key` (the card that now stands for the game) or to the card the
/// menu was opened on (focus_first). Two ticks later: the menu's focus layer restores its own target one tick after
/// the commit that unmounts it, and this must come after that.
///
/// PORT-NOTE: not when a window opened meanwhile. A row that closes the menu and opens one ("Create a filter…", "Manage
/// DLC") had its new window lose the focus to the card behind it here, and the keys then drove the library under the
/// window. The window gives the focus back to the card when it closes.
pub fn close_cover_menu(focus_key: Option<&str>) {
    let order = layer_order(&top_layer());
    let opened = UI_STORE.with(|s| s.cover_menu.as_ref().map(|menu| menu.focus_key.clone()));
    let keys = [focus_key.map(str::to_string), opened];
    UI_STORE.set_cover_menu(None);
    rt::set_timeout(0, move || {
        rt::set_timeout(0, move || {
            if layer_order(&top_layer()) <= order {
                focus_first(&keys);
            }
        });
    });
}

/// is_favorite as a hook: follows library changes (the detail panel's star and X hint).
pub fn use_is_favorite(game_id: Option<&str>) -> bool {
    let games = use_library_store(|s| s.games.clone());
    let remote = use_streaming_store(|s| s.remote.clone());
    let game_id = game_id.filter(|id| !id.is_empty()).map(str::to_string);
    // games, remote: recompute when either library changes.
    use_memo_with((game_id, games, remote), |(game_id, _, _)| {
        game_id.as_deref().is_some_and(is_favorite)
    })
}
