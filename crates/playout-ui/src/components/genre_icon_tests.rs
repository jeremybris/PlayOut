//! The port of GenreIcon.test.tsx.

use dioxus::prelude::*;

use super::console_icon_tests::page::{page_test, El, Page};
use super::genre_icon::GenreIcon;
use crate::lib::steam_tags::TAG_FILTERS;

fn render(id: &str) -> El {
    let id = id.to_string();
    Page::mount(move || rsx! { GenreIcon { genre_id: id.clone() } }).host()
}

/// Genres with one of the user's pictures (scripts/build-genre-icons.ps1) instead of a line icon.
const MASKS: [&str; 10] = [
    "2d",
    "anime",
    "immersive sim",
    "jrpg",
    "metroidvania",
    "minimalist",
    "platformer",
    "puzzle platformer",
    "rts",
    "shooter",
];

#[test]
fn genre_icon_has_an_icon_or_a_picture_for_every_genre() {
    page_test(async {
        for filter in TAG_FILTERS.iter() {
            assert!(
                render(&filter.id).class("genre-icon").is_some(),
                "{}",
                filter.id
            );
        }
    });
}

#[test]
fn genre_icon_paints_every_picture_in_the_text_colour_like_the_line_icons() {
    page_test(async {
        for id in MASKS {
            let host = render(id);
            let mask = host.class("genre-icon--mask");
            assert!(
                mask.as_ref()
                    .and_then(|el| el.attr("style:mask-image"))
                    .is_some_and(|image| image.starts_with("url(")),
                "{id}"
            );
            assert!(host.first(|el| el.tag == "img").is_none(), "{id}");
        }
    });
}

#[test]
fn genre_icon_draws_roguelike_itself() {
    page_test(async {
        assert!(render("roguelike")
            .first(|el| el.tag == "svg" && el.has_class("genre-icon"))
            .is_some());
    });
}

#[test]
fn genre_icon_keeps_an_empty_box_for_an_unknown_genre_so_the_names_line_up() {
    page_test(async {
        let host = render("not a genre");
        assert!(host.class("console-icon").is_some());
        assert!(host.class("genre-icon").is_none());
    });
}
