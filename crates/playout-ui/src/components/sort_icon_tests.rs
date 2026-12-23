//! The port of SortIcon.test.tsx.

use dioxus::prelude::*;
use playout_shared::types::LibrarySortId;

use super::console_icon_tests::page::{page_test, El, Node, Page};
use super::sort_icon::{sort_icon, with_sort_icons};
use crate::lib::library_view::{LibrarySortOption, LIBRARY_SORT_OPTIONS};

fn render(sort: LibrarySortId) -> El {
    Page::mount(move || rsx! { {sort_icon(sort)} }).host()
}

#[test]
fn sort_menu_icons_gives_every_order_an_icon_except_a_z() {
    page_test(async {
        for option in LIBRARY_SORT_OPTIONS.iter() {
            let sort = option.value;
            let shown = render(sort).class("console-icon").is_some();
            assert_eq!(shown, sort != LibrarySortId::TitleAsc, "{sort:?}");
        }
    });
}

#[test]
fn sort_menu_icons_draws_every_icon_in_the_text_colour_the_difficulty_arm_as_a_mask_line_icons_with_a_heavier_stroke(
) {
    page_test(async {
        let difficulty = render(LibrarySortId::Difficulty);
        assert!(difficulty.class("sort-icon__mask").is_some());
        assert!(difficulty.first(|el| el.tag == "img").is_none());
        for sort in [
            LibrarySortId::MostPlayed,
            LibrarySortId::Recent,
            LibrarySortId::Players,
            LibrarySortId::Added,
            LibrarySortId::Release,
        ] {
            assert!(
                render(sort)
                    .first(|el| el.attr("stroke-width") == Some("2.75"))
                    .is_some(),
                "{sort:?}"
            );
        }
    });
}

#[test]
fn sort_menu_icons_keeps_the_order_and_names_adding_icons_an_empty_slot_for_a_z() {
    fn options() -> Vec<LibrarySortOption> {
        vec![
            LibrarySortOption {
                value: LibrarySortId::TitleAsc,
                label: "A-Z".to_string(),
            },
            LibrarySortOption {
                value: LibrarySortId::Size,
                label: "Size".to_string(),
            },
        ]
    }
    fn icon(index: usize) -> El {
        Page::mount(move || rsx! { {with_sort_icons(&options())[index].icon.clone()} }).host()
    }
    page_test(async {
        let labels = Page::new(|| rsx! {}).run(|| {
            with_sort_icons(&options())
                .into_iter()
                .map(|o| o.label)
                .collect::<Vec<_>>()
        });
        assert_eq!(labels, ["A-Z", "Size"]);
        // A-Z: an empty slot only, so its name lines up.
        let slot = icon(0);
        let [Node::El(slot)] = slot.children.as_slice() else {
            panic!("one element: {slot:?}");
        };
        assert_eq!(slot.tag, "span");
        assert_eq!(
            slot.attrs,
            [
                ("class".to_string(), "console-icon".to_string()),
                ("aria-hidden".to_string(), "true".to_string())
            ]
        );
        assert!(slot.children.is_empty());
        assert!(icon(1).class("size-pie").is_some());
    });
}
