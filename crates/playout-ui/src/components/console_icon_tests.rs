//! The port of ConsoleIcon.test.tsx.

/// The mounted component tree the tests of this batch look at.
pub(super) mod page;

use dioxus::prelude::*;

use super::console_icon::ConsoleIcon;
use page::{page_test, El, Page};

fn render(system_id: &'static str) -> El {
    Page::mount(move || rsx! { ConsoleIcon { system_id } }).host()
}

#[test]
fn console_icon_shows_the_systems_console_picture() {
    page_test(async {
        let host = render("snes");
        assert!(host
            .first(|el| el.tag == "img" && el.has_class("console-icon__img"))
            .is_some());
        assert!(host.first(|el| el.tag == "svg").is_none());
    });
}

#[test]
fn console_icon_shows_a_generic_controller_for_a_system_without_a_picture() {
    page_test(async {
        let host = render("pc98");
        assert!(host.first(|el| el.tag == "img").is_none());
        assert!(host
            .first(|el| el.tag == "svg" && el.has_class("console-icon__generic"))
            .is_some());
    });
}
