//! The row of screenshots on a game's page: the port of SteamScreenshots.tsx.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::{Game, PlayOutEvent, PlayOutEventName, SourceId, SteamScreenshot};

use super::screenshot_viewer::ScreenshotViewer;
use crate::api::client::api;
use crate::api_ctx;
use crate::assets::media_url;
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::lib::log::{create_log, Log};
use crate::lib::media::screenshot_urls;
use crate::react::{cleanup, no_cleanup, use_effect_with};
use crate::rt;

const LOG: Log = create_log("steam-screenshots");

/// Focus key of the n-th screenshot of the row (the viewer returns focus to the one it opened from).
fn screenshot_focus_key(index: usize) -> String {
    format!("detail:shot:{index}")
}

/// What main answered for a game.
#[derive(Debug, Clone, PartialEq)]
struct Fetched {
    game_id: String,
    items: Vec<SteamScreenshot>,
}

/// The game's screenshots, in a row (as many as fit) between the release date line and the action bar. Steam games:
/// the screenshots of the game's Steam store page; the ones saved with the game show at once, and main fetches them
/// from Steam's store the first time (and after a month). ROM games: the screenshots their metadata brought (IGDB,
/// ScreenScraper, TheGamesDB), saved on this PC with the game (Refresh metadata fetches them again). A screenshot
/// pressed (A, Enter, click) opens the full-size viewer. Nothing shows for another game, or one without screenshots.
#[component]
pub fn SteamScreenshots(
    game: Game,
    /// The list saved with the game (the game page's details, `get_game_details`: the library the screens keep has no
    /// screenshot lists), shown until main's own answer is in.
    #[props(default)]
    saved: Option<Vec<SteamScreenshot>>,
) -> Element {
    let t = use_t();
    let steam = game.source == SourceId::Steam && game.remote.is_none();
    let rom = game.source == SourceId::Rom && game.remote.is_none();
    // What main answered for this game (it also saves them with the game); before that, what the game has saved.
    let mut fetched = use_signal(|| None::<Fetched>);
    // A saved thumbnail that does not load (its file gone) falls back to Steam's; one Steam no longer serves either
    // leaves the row rather than showing a broken image.
    let mut local_failed = use_signal(HashSet::<String>::new);
    let mut failed = use_signal(HashSet::<String>::new);
    let mut viewing = use_signal(|| None::<usize>);

    use_effect_with((game.id.clone(), steam), move |(id, steam)| {
        if !*steam {
            return no_cleanup();
        }
        let live = Rc::new(Cell::new(true));
        // Detached, with the original's `live` flag: main saves what it fetches, also when the page closed meanwhile.
        rt::spawn_detached({
            let live = live.clone();
            let id = id.clone();
            async move {
                match api().get_steam_screenshots(&id).await {
                    Ok(Some(items)) if live.get() => {
                        fetched.set(Some(Fetched { game_id: id, items }));
                    }
                    Ok(_) => {}
                    Err(err) => LOG.warn(format_args!("getSteamScreenshots failed: {err}")),
                }
            }
        });
        // The background pass saved this game's thumbnails (or a fresh list) while its page is open.
        let off = api_ctx::on(PlayOutEventName::SteamScreenshotsUpdated, {
            let live = live.clone();
            let id = id.clone();
            move |event| {
                let PlayOutEvent::SteamScreenshotsUpdated(update) = event else {
                    return;
                };
                if live.get() && update.game_id == id {
                    // A copy of the handle: this listener is an `Fn`.
                    let mut fetched = fetched;
                    fetched.set(Some(Fetched {
                        game_id: update.game_id.clone(),
                        items: update.items.clone(),
                    }));
                }
            }
        });
        cleanup(move || {
            live.set(false);
            off();
        })
    });

    if !steam && !rom {
        return rsx! {};
    }
    // A ROM's screenshots are saved full size on this PC: each is its own thumbnail.
    let items: Vec<SteamScreenshot> = if rom {
        screenshot_urls(&game)
            .into_iter()
            .map(|url| SteamScreenshot {
                thumbnail: url.clone(),
                full: url,
                local: None,
                missing: None,
                failures: None,
            })
            .collect()
    } else {
        match fetched() {
            Some(answer) if answer.game_id == game.id => answer.items,
            _ => saved.unwrap_or_default(),
        }
    };
    let shown: Vec<SteamScreenshot> = {
        let failed = failed.read();
        let local_failed = local_failed.read();
        items
            .into_iter()
            .filter(|shot| !failed.contains(&shot.thumbnail))
            .map(|mut shot| {
                if saved_thumbnail(&shot).is_some_and(|local| local_failed.contains(local)) {
                    shot.local = None;
                }
                shot
            })
            .collect()
    };
    if shown.is_empty() {
        return rsx! {};
    }
    let keys = row_keys(&shown);
    rsx! {
        div { class: "gdetail__shots", role: "list", aria_label: t.t("gameDetail.screenshots.label"),
            for (i, (key, shot)) in keys.into_iter().zip(shown.iter().cloned()).enumerate() {
                ScreenshotThumb {
                    key: "{key}",
                    shot: shot.clone(),
                    index: i,
                    whole: rom,
                    on_open: move |_| viewing.set(Some(i)),
                    on_error: move |_| match saved_thumbnail(&shot) {
                        Some(local) => {
                            local_failed.write().insert(local.to_string());
                        }
                        None => {
                            failed.write().insert(shot.thumbnail.clone());
                        }
                    },
                }
            }
        }
        if let Some(start) = viewing() {
            ScreenshotViewer { shots: shown, start, on_close: move |_| viewing.set(None) }
        }
    }
}

/// The key of each screenshot of the row: its thumbnail.
///
/// PORT-NOTE: a store page or a scraper can list one picture twice. React showed both under the same key; Dioxus needs
/// every key of a list once (it asserts so in a debug build), so a repeated one gets its place in the row added.
fn row_keys(shots: &[SteamScreenshot]) -> Vec<String> {
    let mut seen = HashSet::new();
    shots
        .iter()
        .enumerate()
        .map(|(i, shot)| {
            if seen.insert(shot.thumbnail.as_str()) {
                shot.thumbnail.clone()
            } else {
                format!("{}#{i}", shot.thumbnail)
            }
        })
        .collect()
}

/// The thumbnail saved on this PC, if there is one (`shot.local` where the original tested it for truth).
fn saved_thumbnail(shot: &SteamScreenshot) -> Option<&str> {
    shot.local.as_deref().filter(|local| !local.is_empty())
}

#[component]
fn ScreenshotThumb(
    shot: SteamScreenshot,
    index: usize,
    /// Shown whole (a ROM's screenshot), not cropped to the tile.
    whole: bool,
    on_open: EventHandler<()>,
    on_error: EventHandler<()>,
) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(screenshot_focus_key(index)),
        on_press: Some(on_open),
        scroll: Some(false.into()),
        ..Default::default()
    });
    // The thumbnail saved on this PC once the background pass has it; Steam's CDN until then.
    let src = media_url(shot.local.as_deref().unwrap_or(&shot.thumbnail));
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            role: "listitem",
            class: cx!(
                "gdetail__shot",
                whole.then_some("gdetail__shot--whole"),
                control.focused.then_some("gdetail__shot--focused")
            ),
            aria_label: t.tv("gameDetail.screenshots.item", translate_vars! { "number" => index + 1 }),
            ..control.props,
            img {
                src: "{src}",
                alt: "",
                loading: "lazy",
                draggable: "false",
                onerror: move |_| on_error.call(()),
            }
        }
    }
}

// PORT-NOTE: SteamScreenshots.tsx has no test file; this checks its pure steps.
#[cfg(test)]
mod tests {
    use super::*;

    fn shot(thumbnail: &str, local: Option<&str>) -> SteamScreenshot {
        SteamScreenshot {
            thumbnail: thumbnail.to_string(),
            full: format!("{thumbnail}-full"),
            local: local.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn a_picture_listed_twice_gets_a_key_of_its_own_each_time() {
        let shots = [shot("a", None), shot("b", None), shot("a", None)];
        assert_eq!(row_keys(&shots), ["a", "b", "a#2"]);
    }

    #[test]
    fn an_empty_saved_thumbnail_counts_as_none() {
        assert_eq!(saved_thumbnail(&shot("a", Some("local"))), Some("local"));
        assert_eq!(saved_thumbnail(&shot("a", Some(""))), None);
        assert_eq!(saved_thumbnail(&shot("a", None)), None);
    }
}
