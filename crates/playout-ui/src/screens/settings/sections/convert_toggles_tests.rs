//! The port of ConvertToggles.test.tsx.
//!
//! Settings › Convert holds the two "new games" switches: Trim Games (moved from Settings › Library, same setting) and
//! Compress games automatically right under it (off by default).

mod api;
#[allow(dead_code)]
#[path = "../../game_detail/game_edit_sheet_tests/page.rs"]
mod page;

use std::sync::Arc;

use dioxus::prelude::*;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{LibrarySettingsPatch, SettingsPatch};

use self::api::SpyApi;
use self::page::{page_test, El, Page};
use super::convert::ConvertSection;
use super::library::LibrarySection;
use crate::api_ctx::provide_api;
use crate::input::focus::{does_focusable_exist, focused_key, init_focus, set_focus};
use crate::store::Shared;

/// A window with `root` in it, everything it asked for answered.
async fn open(root: impl Fn() -> Element + Clone + 'static) -> Page {
    let mut page = Page::new(root);
    page.run(|| {
        provide_api(Arc::new(SpyApi::default()));
        init_focus();
    });
    page.render();
    page.settle().await;
    page
}

/// `render(patch, trim)`; what the section saved is in the list.
async fn render(trim: bool) -> (Page, Arc<Mutex<Vec<SettingsPatch>>>) {
    let patches = Arc::new(Mutex::new(Vec::new()));
    let saved = patches.clone();
    let mut settings = default_settings();
    settings.library.trim_games = trim;
    let settings = Shared::new(settings);
    let page = open(move || {
        let saved = saved.clone();
        rsx! {
            ConvertSection {
                settings: settings.clone(),
                patch: move |patch: SettingsPatch| saved.lock().push(patch),
            }
        }
    })
    .await;
    (page, patches)
}

/// `[...host.querySelectorAll('[role="switch"]')]`.
fn switches(page: &Page) -> Vec<El> {
    page.host().all(&|el| el.attr("role") == Some("switch"))
}

fn label(switch: &El) -> &str {
    switch.attr("aria-label").unwrap_or_default()
}

fn library(library: LibrarySettingsPatch) -> SettingsPatch {
    SettingsPatch {
        library: Some(library),
        ..Default::default()
    }
}

#[test]
fn shows_trim_games_then_compress_games_automatically_right_under_it_both_off_by_default() {
    page_test(async {
        let (page, _) = render(false).await;
        let switches = switches(&page);
        let at = |text: &str| switches.iter().position(|s| label(s).contains(text));
        let trim = at("Trim Games").expect("the Trim Games switch");
        let compress = at("Compress games automatically");
        assert_eq!(compress, Some(trim + 1));
        assert_eq!(switches[trim].attr("aria-checked"), Some("false"));
        assert_eq!(switches[trim + 1].attr("aria-checked"), Some("false"));
    });
}

#[test]
fn the_switches_write_library_trim_games_and_library_auto_compress_games() {
    page_test(async {
        let (mut page, patches) = render(true).await;
        let switches = switches(&page);
        assert_eq!(switches[0].attr("aria-checked"), Some("true"));
        page.click(switches.first().cloned()).await;
        page.click(switches.get(1).cloned()).await;
        assert_eq!(
            *patches.lock(),
            [
                library(LibrarySettingsPatch {
                    trim_games: Some(false),
                    ..Default::default()
                }),
                library(LibrarySettingsPatch {
                    auto_compress_games: Some(true),
                    ..Default::default()
                }),
            ]
        );
    });
}

#[test]
fn trim_games_left_settings_library() {
    page_test(async {
        let source = include_str!("library.rs");
        assert!(!source.contains("trim_games") && !source.contains("auto_compress_games"));
        let settings = Shared::new(default_settings());
        let page = open(move || {
            rsx! {
                LibrarySection { settings: settings.clone(), patch: |_: SettingsPatch| {} }
            }
        })
        .await;
        let switches = switches(&page);
        assert!(!switches.is_empty());
        assert!(!switches.iter().map(label).any(|label| {
            label.contains("Trim Games") || label.contains("Compress games automatically")
        }));
        assert!(!page.run(|| does_focusable_exist("settings:library:trimGames")));
    });
}

#[test]
fn the_controller_reaches_both_switches_by_their_settings_convert_focus_keys() {
    page_test(async {
        let (mut page, _) = render(false).await;
        page.run(|| {
            assert!(does_focusable_exist("settings:convert:trimGames"));
            assert!(does_focusable_exist("settings:convert:autoCompressGames"));
            set_focus("settings:convert:autoCompressGames");
        });
        page.settle().await;
        assert_eq!(
            page.run(focused_key).as_deref(),
            Some("settings:convert:autoCompressGames")
        );
    });
}
