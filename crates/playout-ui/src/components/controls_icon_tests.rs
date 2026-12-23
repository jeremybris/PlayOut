//! The port of ControlsIcon.test.tsx: the light gun picture has thin strokes in the filter menu (like the touch hand)
//! and lucide's 2px on the page's badge.

use dioxus::prelude::*;

use super::console_icon_tests::page::{page_test, El, Page};
use super::controls_icon::LightgunIcon;

fn widths(host: &El) -> Vec<String> {
    host.all(&|el| el.attr("stroke-width").is_some())
        .iter()
        .filter_map(|el| el.attr("stroke-width").map(str::to_string))
        .collect()
}

#[test]
fn lightgun_icon_draws_the_badge_with_the_lucide_icons_2px_body_stroke() {
    page_test(async {
        let host =
            Page::mount(|| rsx! { LightgunIcon { class: "gdetail__players-icon", bold: true } })
                .host();
        assert!(host.class("gdetail__players-icon").is_some());
        assert_eq!(widths(&host), ["2", "1.8", "1.8"]);
    });
}

#[test]
fn lightgun_icon_keeps_the_thinner_strokes_in_the_filter_menu() {
    page_test(async {
        let host = Page::mount(|| rsx! { LightgunIcon {} }).host();
        assert_eq!(widths(&host), ["1.5", "1.3", "1.3"]);
    });
}
