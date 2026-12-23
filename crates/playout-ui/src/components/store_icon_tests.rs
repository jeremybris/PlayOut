//! The port of StoreIcon.test.tsx.

use dioxus::prelude::*;

use super::console_icon_tests::page::{page_test, Page};
use super::store_icon::StoreIcon;

/// The `aria-label` of the badge shown for a store id.
fn badge_label(store_id: &'static str) -> Option<String> {
    let host = Page::mount(move || rsx! { StoreIcon { store_id } }).host();
    let badge = host.class("badge")?;
    badge.attr("aria-label").map(str::to_string)
}

#[test]
fn store_icon_shows_the_stores_badge() {
    page_test(async {
        assert_eq!(badge_label("steam").as_deref(), Some("Steam"));
        assert_eq!(badge_label("xbox").as_deref(), Some("Xbox"));
    });
}

#[test]
fn store_icon_shows_the_pc_badge_for_other() {
    page_test(async {
        assert_eq!(badge_label("*other").as_deref(), Some("PC"));
    });
}
